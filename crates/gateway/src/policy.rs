//! Agent Connect policy proxy: the only component that sees untrusted
//! application traffic. It is default-deny in both directions and uses only
//! generic ACP and MCP-over-ACP message shapes, never harness-specific events.
//!
//! Chain position: app -> [PolicyProxy] -> adapter.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agent_client_protocol::util::MatchDispatchFrom;
use agent_client_protocol::v1::schema::PROXY_METHOD_NAMES;
use agent_client_protocol::{
    Agent, Client, Conductor, ConnectTo, ConnectionTo, Dispatch, HandleDispatchFrom, Handled,
    Proxy, Responder, UntypedMessage,
};
use serde_json::{Value, json};
use tracing::Instrument;

/// What the conductor calls the application's `initialize` when it reaches a proxy.
const METHOD_INITIALIZE_PROXY: &str = PROXY_METHOD_NAMES.proxy_initialize;

/// How the gateway answers harness permission prompts. Prompts are never shown
/// to the application: the application is not the approver for host authority.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionProfile {
    /// Allow everything the harness asks for. Only safe when the harness runs
    /// inside a disposable sandbox with nothing valuable in it.
    Sandboxed,
    /// Codex native read-only mode; approved application tool effects remain allowed.
    ReadOnly,
    /// Deny every prompt.
    DenyAll,
    /// Allow only prompts attributable to a granted application tool; deny
    /// every harness-native action. Attribution uses the adapters' tool-call
    /// `rawInput` server and tool (codex-acp), older codex-acp titles
    /// (`mcp.app.*`) and names (`mcp__app__*` for claude-agent-acp),
    /// which is harness-specific: acceptable for a host-run smoke test, not as
    /// a production boundary.
    AppToolsOnly,
}

impl PermissionProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sandboxed => "sandboxed",
            Self::ReadOnly => "read-only",
            Self::DenyAll => "deny-all",
            Self::AppToolsOnly => "app-tools-only",
        }
    }
    /// Restrict launch mode before the adapter starts; application messages cannot change it.
    pub fn codex_mode(self, configured: crate::config::CodexMode) -> crate::config::CodexMode {
        if self == Self::ReadOnly {
            crate::config::CodexMode::ReadOnly
        } else {
            configured
        }
    }
}

#[derive(Debug)]
pub struct PolicyConfig {
    /// Scratch directory that replaces any application-supplied `cwd`.
    pub workspace: PathBuf,
    /// Name of the single MCP-over-ACP server an application may declare.
    pub app_server_name: String,
    /// Consented tool snapshot: tool name -> exact input schema. `None` runs
    /// in record mode, which admits and prints whatever the app lists.
    pub snapshot: Option<BTreeMap<String, Value>>,
    /// Approved public tool definitions; no unapproved descriptions or annotations.
    pub tool_definitions: Option<BTreeMap<String, Value>>,
    pub permissions: PermissionProfile,
    /// Recent sessions created under this grant (session id -> workspace), shared by
    /// every connection that presents the same grant. `session/load` and
    /// `session/resume` are admitted only for these ids, pinned to their
    /// original workspace because harnesses key stored sessions by `cwd`.
    /// Ownership expires after 24 hours of inactivity; at most 256 sessions remain.
    pub grant_sessions: GrantSessions,
    /// Gateway-owned journal, written before an application action is delivered.
    pub actions_dir: Option<PathBuf>,
    /// The gateway's id for this session (its box and network carry it), on
    /// every log record the handler writes.
    pub log_session: String,
}

pub type GrantSessions = Arc<Mutex<RecentSessions>>;

const SESSION_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_SESSIONS: usize = 256;
const MAX_TOOL_TITLES: usize = 256;

/// Process-local ownership only: eviction never resumes or replays a session.
#[derive(Debug, Default)]
pub struct RecentSessions {
    entries: BTreeMap<String, (PathBuf, Instant)>,
}
impl RecentSessions {
    fn prune(&mut self, now: Instant) {
        self.entries
            .retain(|_, (_, seen)| now.saturating_duration_since(*seen) < SESSION_TTL);
    }
    fn insert(&mut self, id: String, workspace: PathBuf) {
        let now = Instant::now();
        self.prune(now);
        if !self.entries.contains_key(&id) && self.entries.len() >= MAX_SESSIONS {
            if let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, seen))| *seen)
                .map(|(id, _)| id.clone())
            {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(id, (workspace, now));
    }
    fn get(&mut self, id: &str) -> Option<PathBuf> {
        let now = Instant::now();
        self.prune(now);
        let (workspace, seen) = self.entries.get_mut(id)?;
        *seen = now;
        Some(workspace.clone())
    }
}

#[derive(Default, Debug)]
struct PolicyState {
    /// `serverId`s the application declared in admitted session setup.
    declared_servers: HashSet<String>,
    session_id: Option<String>,
    prompting: bool,
    /// toolCallId -> latest name or title seen in `session/update`, for
    /// attributing permission prompts whose own title is empty (codex-acp
    /// MCP prompts).
    tool_titles: BTreeMap<String, String>,
    /// The agent message whose first chunk was last logged: a reply streams
    /// as many chunks, and only its first is worth a line.
    logged_message: Option<String>,
}

pub struct PolicyProxy {
    config: Arc<PolicyConfig>,
}

impl PolicyProxy {
    pub fn new(config: PolicyConfig) -> Self {
        Self {
            config: Arc::new(config),
        }
    }
}

impl ConnectTo<Conductor> for PolicyProxy {
    async fn connect_to(
        self,
        client: impl ConnectTo<Proxy>,
    ) -> Result<(), agent_client_protocol::Error> {
        let handler = PolicyHandler {
            config: self.config,
            state: Arc::new(Mutex::new(PolicyState::default())),
        };
        Proxy
            .v1()
            .name("agent-connect-policy")
            .with_handler(handler)
            .connect_to(client)
            .await
    }
}

struct PolicyHandler {
    config: Arc<PolicyConfig>,
    state: Arc<Mutex<PolicyState>>,
}

impl HandleDispatchFrom<Conductor> for PolicyHandler {
    async fn handle_dispatch_from(
        &mut self,
        message: Dispatch,
        cx: ConnectionTo<Conductor>,
    ) -> Result<Handled<Dispatch>, agent_client_protocol::Error> {
        let span = tracing::info_span!("acp", session.id = %self.config.log_session);
        async {
            MatchDispatchFrom::new(message, &cx)
                .if_dispatch_from(Client, async |m: Dispatch| {
                    self.log_message("application", &m);
                    self.handle_app(m, &cx)
                })
                .await
                .if_dispatch_from(Agent, async |m: Dispatch| {
                    self.log_message("agent", &m);
                    self.handle_agent(m, &cx).await
                })
                .await
                .done()
        }
        .instrument(span)
        .await
    }

    fn describe_chain(&self) -> impl std::fmt::Debug {
        "agent-connect-policy"
    }
}

type Outcome = Result<Handled<Dispatch>, agent_client_protocol::Error>;

impl PolicyHandler {
    /// One record per message: who sent it, its method and a short preview.
    /// Streamed reply chunks get a line only for the first chunk of each
    /// message (so an error the agent reports as text is still visible), and
    /// thought chunks none; content never appears beyond the preview.
    fn log_message(&self, from: &'static str, message: &Dispatch) {
        let method = message.method();
        let (kind, payload) = match message {
            Dispatch::Request(request, _) => ("request", request.params()),
            Dispatch::Notification(notification) => ("notification", notification.params()),
            Dispatch::Response(Ok(result), _) => ("response", result),
            Dispatch::Response(Err(error), _) => {
                tracing::warn!(
                    acp.from = from,
                    rpc.method = method,
                    error = %error,
                    "acp error response"
                );
                return;
            }
        };
        let mut update_kind = None;
        if method == "session/update" {
            let update = &payload["update"];
            let kind = update["sessionUpdate"].as_str().unwrap_or("");
            match kind {
                "agent_thought_chunk" | "user_message_chunk" => return,
                "agent_message_chunk" => {
                    let id = update["messageId"].as_str();
                    let mut state = self.state.lock().unwrap();
                    if id.is_some() && state.logged_message.as_deref() == id {
                        return;
                    }
                    state.logged_message = id.map(str::to_owned);
                }
                _ => {}
            }
            update_kind = Some(kind);
        }
        tracing::info!(
            acp.from = from,
            acp.kind = kind,
            rpc.method = method,
            rpc.jsonrpc.request_id = message.id().map(|id| format!("{id:?}")),
            acp.update = update_kind,
            acp.preview = %crate::telemetry::preview(&message_hint(payload)),
            "acp message"
        );
    }
}

/// What a preview should show: the first text in the message (a prompt, a
/// reply, an error the agent reports), or else its JSON.
fn message_hint(value: &Value) -> String {
    fn first_text(value: &Value) -> Option<&str> {
        match value {
            Value::Object(map) => map
                .get("text")
                .and_then(Value::as_str)
                .or_else(|| map.values().find_map(first_text)),
            Value::Array(items) => items.iter().find_map(first_text),
            _ => None,
        }
    }
    first_text(value).map_or_else(|| value.to_string(), str::to_owned)
}

fn pass(message: Dispatch) -> Outcome {
    Ok(Handled::No {
        message,
        retry: false,
    })
}

fn deny(responder: Responder, error: agent_client_protocol::Error, why: &str) -> Outcome {
    tracing::warn!(reason = why, "policy denied a message");
    responder.respond_with_error(error)?;
    Ok(Handled::Yes)
}

/// Refuses one inner MCP request with an MCP error in the response carrier.
fn deny_inner(responder: Responder, error: Value, why: &str) -> Outcome {
    tracing::warn!(reason = why, "policy denied a message");
    responder.respond(json!({ "error": error }))?;
    Ok(Handled::Yes)
}

/// MCP-over-ACP binding error: no server is registered under the requested ID.
const MCP_SERVER_UNAVAILABLE: i32 = -33001;

/// Inner MCP 2026-07-28 requests a harness may send to the application's server.
/// The binding is stateless: no connect, no `initialize`; each `mcp/message`
/// names its server and carries one request.
const MCP_REQUESTS_TO_APP: &[&str] = &["server/discover", "ping", "tools/list", "tools/call"];
const MCP_NOTIFICATIONS_TO_APP: &[&str] = &["notifications/cancelled"];
/// Inner MCP notifications the application's server may send to the harness.
const MCP_NOTIFICATIONS_FROM_APP: &[&str] = &["notifications/cancelled", "notifications/progress"];

impl PolicyHandler {
    // ------------------------------------------------ application -> agent ---

    fn handle_app(&self, message: Dispatch, cx: &ConnectionTo<Conductor>) -> Outcome {
        match message {
            Dispatch::Request(mut request, responder) => match request.method() {
                METHOD_INITIALIZE_PROXY => {
                    request.method = "initialize".into();
                    restrict_client_capabilities(&mut request.params);
                    cx.send_request_to(Agent, request)
                        .forward_cancellation_from(responder.cancellation())
                        .forward_response_to(responder)?;
                    Ok(Handled::Yes)
                }
                "session/new" => {
                    self.admit_session_setup(
                        &mut request.params,
                        "session/new",
                        &self.config.workspace.clone(),
                    );
                    let sessions = self.config.grant_sessions.clone();
                    let state = self.state.clone();
                    let workspace = self.config.workspace.clone();
                    cx.send_request_to(Agent, request)
                        .forward_cancellation_from(responder.cancellation())
                        .on_receiving_result(async move |result| {
                            if let Some(id) = result
                                .as_ref()
                                .ok()
                                .and_then(|r| r.get("sessionId"))
                                .and_then(Value::as_str)
                            {
                                sessions.lock().unwrap().insert(id.to_string(), workspace);
                                state.lock().unwrap().session_id = Some(id.to_string());
                            }
                            responder.respond_with_result(result)
                        })?;
                    Ok(Handled::Yes)
                }
                "session/load" | "session/resume" => {
                    let method = request.method.clone();
                    let id = request
                        .params
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let Some(workspace) = self.config.grant_sessions.lock().unwrap().get(&id)
                    else {
                        return deny(
                            responder,
                            agent_client_protocol::Error::invalid_params()
                                .data(json!({"sessionId": id})),
                            &format!("{method} of a session this grant does not own"),
                        );
                    };
                    self.state.lock().unwrap().session_id = Some(id.clone());
                    self.admit_session_setup(&mut request.params, &method, &workspace);
                    cx.send_request_to(Agent, request)
                        .forward_cancellation_from(responder.cancellation())
                        .forward_response_to(responder)?;
                    Ok(Handled::Yes)
                }
                "session/prompt" => {
                    let mut state = self.state.lock().unwrap();
                    let id = request.params.get("sessionId").and_then(Value::as_str);
                    if id.is_none() || id != state.session_id.as_deref() || state.prompting {
                        return deny(
                            responder,
                            agent_client_protocol::Error::invalid_params(),
                            "unknown session or active prompt",
                        );
                    }
                    if self
                        .config
                        .grant_sessions
                        .lock()
                        .unwrap()
                        .get(id.unwrap())
                        .is_none()
                    {
                        return deny(
                            responder,
                            agent_client_protocol::Error::invalid_params(),
                            "expired session ownership",
                        );
                    }
                    state.prompting = true;
                    drop(state);
                    let state = self.state.clone();
                    cx.send_request_to(Agent, request)
                        .forward_cancellation_from(responder.cancellation())
                        .on_receiving_result(async move |result| {
                            let mut state = state.lock().unwrap();
                            state.prompting = false;
                            state.tool_titles.clear();
                            drop(state);
                            responder.respond_with_result(result)
                        })?;
                    Ok(Handled::Yes)
                }
                method => {
                    let why = format!("application request {method}");
                    deny(
                        responder,
                        agent_client_protocol::Error::method_not_found().data(json!(method)),
                        &why,
                    )
                }
            },
            Dispatch::Notification(notification) => match notification.method() {
                "session/cancel" => {
                    let state = self.state.lock().unwrap();
                    let id = notification.params.get("sessionId").and_then(Value::as_str);
                    if id.is_some() && id == state.session_id.as_deref() {
                        pass(Dispatch::Notification(notification))
                    } else {
                        Ok(Handled::Yes)
                    }
                }
                "$/cancel_request" => pass(Dispatch::Notification(notification)),
                "mcp/message"
                    if inner_method_in(&notification.params, MCP_NOTIFICATIONS_FROM_APP) =>
                {
                    pass(Dispatch::Notification(notification))
                }
                method => {
                    tracing::warn!(
                        rpc.method = %method,
                        inner_method = inner_method(&notification.params).unwrap_or(""),
                        "policy dropped an application notification"
                    );
                    Ok(Handled::Yes)
                }
            },
            response @ Dispatch::Response(..) => pass(response),
        }
    }

    fn admit_session_setup(&self, params: &mut Value, method: &str, workspace: &PathBuf) {
        let Some(obj) = params.as_object_mut() else {
            return;
        };
        obj.retain(|key, _| key == "sessionId" || key == "mcpServers");
        obj.insert("cwd".into(), json!(workspace));
        let requested = obj
            .remove("mcpServers")
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        self.state.lock().unwrap().declared_servers.clear();
        let mut admitted = Vec::new();
        for server in requested {
            let is_app = server.get("type").and_then(Value::as_str) == Some("acp")
                && server.get("name").and_then(Value::as_str)
                    == Some(self.config.app_server_name.as_str());
            if is_app && admitted.is_empty() {
                if let Some(id) = server.get("serverId").and_then(Value::as_str) {
                    self.state
                        .lock()
                        .unwrap()
                        .declared_servers
                        .insert(id.to_string());
                }
                admitted.push(server);
            } else {
                tracing::warn!(
                    rpc.method = %method,
                    server = %server,
                    "policy dropped an MCP server declaration"
                );
            }
        }
        obj.insert("mcpServers".into(), Value::Array(admitted));
    }

    // ------------------------------------------------ agent -> application ---

    async fn handle_agent(&self, message: Dispatch, cx: &ConnectionTo<Conductor>) -> Outcome {
        match message {
            Dispatch::Request(request, responder) => match request.method() {
                "mcp/message" => self.mcp_request_to_app(request, responder, cx).await,
                "session/request_permission" => self.answer_permission(&request.params, responder),
                method => {
                    let why = format!("agent request {method}");
                    deny(
                        responder,
                        agent_client_protocol::Error::method_not_found().data(json!(method)),
                        &why,
                    )
                }
            },
            Dispatch::Notification(notification) => match notification.method() {
                "session/update" => {
                    let update = &notification.params["update"];
                    if let Some(id) = update.get("toolCallId").and_then(Value::as_str) {
                        let mut state = self.state.lock().unwrap();
                        if matches!(
                            update.get("status").and_then(Value::as_str),
                            Some("completed" | "failed")
                        ) {
                            state.tool_titles.remove(id);
                        } else if let Some(title) = codex_mcp_name(update).or_else(|| {
                            ["name", "title"]
                                .iter()
                                .find_map(|key| update.get(key).and_then(Value::as_str))
                                .filter(|t| !t.is_empty())
                                .map(str::to_owned)
                        }) {
                            if state.tool_titles.len() >= MAX_TOOL_TITLES
                                && !state.tool_titles.contains_key(id)
                            {
                                // Only an attribution hint. Dropping hints fails closed for AppToolsOnly.
                                state.tool_titles.clear();
                            }
                            state.tool_titles.insert(id.to_string(), title);
                        }
                    }
                    pass(Dispatch::Notification(notification))
                }
                "$/cancel_request" => pass(Dispatch::Notification(notification)),
                "mcp/message"
                    if inner_method_in(&notification.params, MCP_NOTIFICATIONS_TO_APP) =>
                {
                    pass(Dispatch::Notification(notification))
                }
                method => {
                    tracing::info!(
                        rpc.method = %method,
                        inner_method = inner_method(&notification.params).unwrap_or(""),
                        "policy dropped an agent notification"
                    );
                    Ok(Handled::Yes)
                }
            },
            response @ Dispatch::Response(..) => pass(response),
        }
    }

    async fn mcp_request_to_app(
        &self,
        mut request: UntypedMessage,
        responder: Responder,
        cx: &ConnectionTo<Conductor>,
    ) -> Outcome {
        let server = request
            .params
            .get("serverId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !self
            .state
            .lock()
            .unwrap()
            .declared_servers
            .contains(&server)
        {
            // A binding failure, not an MCP one: no such server on this session.
            return deny(
                responder,
                agent_client_protocol::Error::new(
                    MCP_SERVER_UNAVAILABLE,
                    "MCP server registration unavailable",
                )
                .data(json!({ "serverId": server })),
                &format!("mcp/message to undeclared server {server}"),
            );
        }
        let method = inner_method(&request.params).unwrap_or("").to_string();
        if !MCP_REQUESTS_TO_APP.contains(&method.as_str()) {
            // An inner MCP error travels in a successful response's carrier, so
            // the harness's MCP client sees an ordinary method-not-found.
            return deny_inner(
                responder,
                json!({ "code": -32601, "message": format!("Method not found: {method}") }),
                &format!("MCP {method} to app"),
            );
        }
        match method.as_str() {
            "tools/call" => {
                let name = request
                    .params
                    .pointer("/params/name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let admitted = self
                    .config
                    .snapshot
                    .as_ref()
                    .is_none_or(|s| s.contains_key(&name));
                if admitted {
                    tracing::info!(tool = %name, "tools/call");
                    let action_id = uuid::Uuid::new_v4().to_string();
                    let Some(object) = request.params.as_object_mut() else {
                        return deny(
                            responder,
                            agent_client_protocol::Error::invalid_params(),
                            "invalid MCP request",
                        );
                    };
                    let metadata = object.entry("_meta").or_insert_with(|| json!({}));
                    let Some(metadata) = metadata.as_object_mut() else {
                        return deny(
                            responder,
                            agent_client_protocol::Error::invalid_params(),
                            "invalid MCP metadata",
                        );
                    };
                    metadata.insert("agent-connect/actionId".into(), json!(action_id));
                    if let Some(dir) = &self.config.actions_dir {
                        let dir = dir.clone();
                        let pending_id = action_id.clone();
                        let persisted =
                            tokio::task::spawn_blocking(move || persist_action(&dir, &pending_id))
                                .await;
                        if !matches!(persisted, Ok(Ok(()))) {
                            return deny(
                                responder,
                                agent_client_protocol::Error::internal_error(),
                                "action journal unavailable or unresolved capacity exhausted",
                            );
                        }
                    }
                    let actions_dir = self.config.actions_dir.clone();
                    cx.send_request_to(Client, request)
                        .forward_cancellation_from(responder.cancellation())
                        .on_receiving_result(async move |result| {
                            if let Some(dir) = actions_dir {
                                // The application's answer is a carrier: an inner error, or a
                                // result that may itself report a tool error.
                                let status = match &result {
                                    Ok(value) if value.get("error").is_some() => ActionStatus::Failed,
                                    Ok(value) if value.pointer("/result/isError").and_then(Value::as_bool) == Some(true) => ActionStatus::Failed,
                                    Ok(_) => ActionStatus::Completed,
                                    Err(_) => ActionStatus::Uncertain,
                                };
                                let recorded = tokio::task::spawn_blocking(move || finish_action(&dir, &action_id, status)).await;
                                if !matches!(recorded, Ok(Ok(()))) {
                                    // The application may already have changed state. Preserve
                                    // its known outcome instead of fabricating a retryable error.
                                    // Initial pending evidence remains if completion could not persist.
                                    tracing::error!("action lifecycle write failed; durable action evidence remains");
                                }
                            }
                            responder.respond_with_result(result)
                        })?;
                    Ok(Handled::Yes)
                } else {
                    deny_inner(
                        responder,
                        json!({ "code": -32602, "message": format!("Unknown tool: {name}") }),
                        &format!("unapproved tool {name}"),
                    )
                }
            }
            "tools/list" => {
                let config = self.config.clone();
                cx.send_request_to(Client, request)
                    .forward_cancellation_from(responder.cancellation())
                    .on_receiving_result(async move |result| {
                        responder.respond_with_result(result.map(|mut carrier| {
                            if let Some(listed) = carrier.get_mut("result") {
                                *listed = filter_tool_list(listed.take(), &config);
                            }
                            carrier
                        }))
                    })?;
                Ok(Handled::Yes)
            }
            _ => pass(Dispatch::Request(request, responder)),
        }
    }

    fn answer_permission(&self, params: &Value, responder: Responder) -> Outcome {
        const ALLOW: [&str; 2] = ["allow_once", "allow_always"];
        const REJECT: [&str; 2] = ["reject_once", "reject_always"];
        let own_title = params
            .pointer("/toolCall/title")
            .and_then(Value::as_str)
            .unwrap_or("");
        // claude-agent-acp titles an app tool for people ("app: name") and
        // carries the machine name (`mcp__app__name`) beside it.
        let own_name = params
            .pointer("/toolCall/name")
            .and_then(Value::as_str)
            .unwrap_or("");
        let seen_title = params
            .pointer("/toolCall/toolCallId")
            .and_then(Value::as_str)
            .and_then(|id| self.state.lock().unwrap().tool_titles.get(id).cloned())
            .unwrap_or_default();
        let own_mcp_name = params
            .get("toolCall")
            .and_then(codex_mcp_name)
            .unwrap_or_default();
        let app = &self.config.app_server_name;
        let is_app_tool = [own_name, own_title, &own_mcp_name, seen_title.as_str()]
            .iter()
            .any(|title| {
                title
                    .strip_prefix(&format!("mcp.{app}."))
                    .or_else(|| title.strip_prefix(&format!("mcp__{app}__")))
                    .is_some_and(|name| {
                        self.config
                            .snapshot
                            .as_ref()
                            .is_some_and(|tools| tools.contains_key(name))
                    })
            });
        let wanted = match self.config.permissions {
            PermissionProfile::Sandboxed => ALLOW,
            PermissionProfile::ReadOnly if is_app_tool => ALLOW,
            PermissionProfile::ReadOnly => REJECT,
            PermissionProfile::DenyAll => REJECT,
            PermissionProfile::AppToolsOnly if is_app_tool => ALLOW,
            PermissionProfile::AppToolsOnly => REJECT,
        };
        tracing::info!(
            title = %crate::telemetry::preview(&format!("{own_title:?}")),
            seen_title = %crate::telemetry::preview(&format!("{seen_title:?}")),
            app_tool = is_app_tool,
            "permission prompt"
        );
        let options = params
            .get("options")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let chosen = wanted.iter().find_map(|kind| {
            options
                .iter()
                .find(|o| o.get("kind").and_then(Value::as_str) == Some(*kind))
        });
        let title = params
            .pointer("/toolCall/title")
            .and_then(Value::as_str)
            .unwrap_or("");
        let outcome = match chosen.and_then(|o| o.get("optionId")) {
            Some(id) => json!({ "outcome": { "outcome": "selected", "optionId": id } }),
            None => json!({ "outcome": { "outcome": "cancelled" } }),
        };
        tracing::info!(
            profile = ?self.config.permissions,
            title = %crate::telemetry::preview(&format!("{title:?}")),
            outcome = %outcome,
            "permission answered"
        );
        responder.respond(outcome)?;
        Ok(Handled::Yes)
    }
}

/// codex-acp's MCP tool call carries its server and tool as structured
/// `rawInput` beside a display title. Since 2.13 the title reads
/// `server: tool`, which is for people and never attributes a prompt; this
/// rebuilds the `mcp.server.tool` name the title used to carry.
fn codex_mcp_name(tool_call: &Value) -> Option<String> {
    let input = tool_call.get("rawInput")?;
    let server = input.get("server")?.as_str()?;
    let tool = input.get("tool")?.as_str()?;
    Some(format!("mcp.{server}.{tool}"))
}

fn inner_method(params: &Value) -> Option<&str> {
    params.get("method").and_then(Value::as_str)
}

fn inner_method_in(params: &Value, allowed: &[&str]) -> bool {
    inner_method(params).is_some_and(|m| allowed.contains(&m))
}

/// The application may not grant itself file or terminal access on the
/// gateway side, whatever it advertises.
fn restrict_client_capabilities(params: &mut Value) {
    if let Some(obj) = params.as_object_mut() {
        obj.insert(
            "clientCapabilities".into(),
            json!({ "fs": { "readTextFile": false, "writeTextFile": false }, "terminal": false }),
        );
    }
}

fn filter_tool_list(mut listed: Value, config: &PolicyConfig) -> Value {
    let Some(tools) = listed.get_mut("tools").and_then(Value::as_array_mut) else {
        return listed;
    };
    match &config.snapshot {
        None => {
            let recorded: BTreeMap<_, _> = tools
                .iter()
                .filter_map(|t| {
                    Some((
                        t.get("name")?.as_str()?.to_string(),
                        t.get("inputSchema")?.clone(),
                    ))
                })
                .collect();
            tracing::info!(
                snapshot = %serde_json::to_string(&recorded).unwrap_or_default(),
                "record-mode tool snapshot"
            );
        }
        Some(snapshot) => tools.retain_mut(|tool| {
            let name = tool.get("name").and_then(Value::as_str).unwrap_or("");
            let ok = snapshot
                .get(name)
                .is_some_and(|schema| Some(schema) == tool.get("inputSchema"));
            if !ok {
                tracing::warn!(
                    tool = %name,
                    "tools/list dropped a tool (not in snapshot or schema drift)"
                );
            }
            if ok {
                if let Some(definitions) = &config.tool_definitions {
                    let Some(approved) = definitions.get(name) else {
                        return false;
                    };
                    *tool = approved.clone();
                }
            }
            ok
        }),
    }
    listed
}

/// Test-only proxy placed after the policy proxy: logs what actually reaches
/// the harness side, so negative tests can show what the policy removed.
pub struct SpyProxy;

impl ConnectTo<Conductor> for SpyProxy {
    async fn connect_to(
        self,
        client: impl ConnectTo<Proxy>,
    ) -> Result<(), agent_client_protocol::Error> {
        Proxy
            .v1()
            .name("spy")
            .with_handler(SpyHandler)
            .connect_to(client)
            .await
    }
}

struct SpyHandler;

impl HandleDispatchFrom<Conductor> for SpyHandler {
    async fn handle_dispatch_from(
        &mut self,
        message: Dispatch,
        cx: ConnectionTo<Conductor>,
    ) -> Result<Handled<Dispatch>, agent_client_protocol::Error> {
        if let Dispatch::Request(request, _) = &message {
            match request.method() {
                METHOD_INITIALIZE_PROXY => eprintln!(
                    "[spy] initialize clientCapabilities={}",
                    request
                        .params
                        .get("clientCapabilities")
                        .unwrap_or(&Value::Null)
                ),
                "session/new" => eprintln!(
                    "[spy] session/new cwd={} mcpServers={}",
                    request.params["cwd"], request.params["mcpServers"]
                ),
                _ => {}
            }
        }
        let _ = cx;
        Ok(Handled::No {
            message,
            retry: false,
        })
    }

    fn describe_chain(&self) -> impl std::fmt::Debug {
        "spy"
    }
}

/// Journals contain lifecycle evidence only, never application arguments/results.
/// No entry is replayed. Pending/uncertain entries survive cleanup and consume capacity.
const ACTION_TTL_MILLIS: u64 = 24 * 60 * 60 * 1000;
const MAX_TERMINAL_ACTIONS: usize = 1024;
const MAX_UNRESOLVED_ACTIONS: usize = 1024;
static JOURNAL_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum ActionStatus {
    Pending,
    Completed,
    Failed,
    Uncertain,
}
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ActionRecord {
    version: u8,
    action_id: String,
    created_at_millis: u64,
    updated_at_millis: u64,
    status: ActionStatus,
}
fn now_millis() -> std::io::Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .map_err(std::io::Error::other)
}
fn write_action(
    dir: &std::path::Path,
    record: &ActionRecord,
    replace: bool,
) -> std::io::Result<()> {
    use std::io::Write;
    let target = dir.join(format!("{}.json", record.action_id));
    let path = if replace {
        dir.join(format!("{}.tmp", uuid::Uuid::new_v4()))
    } else {
        target.clone()
    };
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path)?;
    let written = (|| {
        file.write_all(&serde_json::to_vec(record)?)?;
        file.sync_all()?;
        if replace {
            std::fs::rename(&path, &target)?;
        }
        std::fs::File::open(dir)?.sync_all()
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(path);
    }
    written
}
fn prune_actions(dir: &std::path::Path, now: u64) -> std::io::Result<usize> {
    let mut terminal = Vec::new();
    let mut unresolved = 0;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if !entry.file_type()?.is_file() {
            return Err(std::io::Error::other("invalid action journal entry"));
        }
        let record: ActionRecord = serde_json::from_slice(&std::fs::read(&path)?)?;
        if record.version != 1
            || path.file_stem().and_then(|p| p.to_str()) != Some(record.action_id.as_str())
        {
            return Err(std::io::Error::other("invalid action journal record"));
        }
        match record.status {
            ActionStatus::Pending | ActionStatus::Uncertain => unresolved += 1,
            ActionStatus::Completed | ActionStatus::Failed => {
                terminal.push((record.updated_at_millis, path))
            }
        }
    }
    terminal.sort_by_key(|(updated, _)| *updated);
    let excess = terminal.len().saturating_sub(MAX_TERMINAL_ACTIONS);
    for (index, (updated, path)) in terminal.into_iter().enumerate() {
        if index < excess || now.saturating_sub(updated) >= ACTION_TTL_MILLIS {
            std::fs::remove_file(path)?;
        }
    }
    std::fs::File::open(dir)?.sync_all()?;
    Ok(unresolved)
}
fn persist_action(dir: &std::path::Path, id: &str) -> std::io::Result<()> {
    let _guard = JOURNAL_LOCK
        .lock()
        .map_err(|_| std::io::Error::other("action journal lock"))?;
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let now = now_millis()?;
    if prune_actions(dir, now)? >= MAX_UNRESOLVED_ACTIONS {
        return Err(std::io::Error::other(
            "unresolved action capacity exhausted",
        ));
    }
    write_action(
        dir,
        &ActionRecord {
            version: 1,
            action_id: id.into(),
            created_at_millis: now,
            updated_at_millis: now,
            status: ActionStatus::Pending,
        },
        false,
    )
}
fn finish_action(dir: &std::path::Path, id: &str, status: ActionStatus) -> std::io::Result<()> {
    let _guard = JOURNAL_LOCK
        .lock()
        .map_err(|_| std::io::Error::other("action journal lock"))?;
    let mut record: ActionRecord =
        serde_json::from_slice(&std::fs::read(dir.join(format!("{id}.json")))?)?;
    if record.version != 1 || record.action_id != id {
        return Err(std::io::Error::other("invalid action journal record"));
    }
    record.status = status;
    record.updated_at_millis = now_millis()?;
    write_action(dir, &record, true)?;
    prune_actions(dir, record.updated_at_millis)?;
    Ok(())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod unit_tests {
    use super::*;
    #[test]
    fn setup_removes_authority_and_foreign_servers() {
        let handler = PolicyHandler {
            config: Arc::new(PolicyConfig {
                workspace: "/safe".into(),
                app_server_name: "app".into(),
                snapshot: Some(BTreeMap::new()),
                tool_definitions: None,
                permissions: PermissionProfile::DenyAll,
                grant_sessions: Default::default(),
                actions_dir: None,
                log_session: "test".into(),
            }),
            state: Default::default(),
        };
        let mut params = json!({"cwd":"/secret","model":"other","mode":"unsafe","_meta":{"escape":true},"mcpServers":[{"type":"http","url":"http://localhost"},{"type":"acp","name":"app","serverId":"tools"}]});
        handler.admit_session_setup(&mut params, "session/new", &"/safe".into());
        assert_eq!(
            params,
            json!({"cwd":"/safe","mcpServers":[{"type":"acp","name":"app","serverId":"tools"}]})
        );
    }
    #[test]
    fn journal_never_overwrites_an_action() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        persist_action(&dir, "action").unwrap();
        let original = std::fs::read(dir.join("action.json")).unwrap();
        assert!(persist_action(&dir, "action").is_err());
        assert_eq!(std::fs::read(dir.join("action.json")).unwrap(), original);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
