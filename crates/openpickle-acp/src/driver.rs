//! Pickle ACP driver backed directly by [`openpickle_api::PickleClient`].

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::StreamExt as _;
use openpickle_api::attachment::AttachmentFile;
use openpickle_api::events::{ChatEvent, PickleEvent, RoomEvent};
use openpickle_api::{
    AgentRequest, CardState, ChatRequestAnswer, ClientOptions, ClientProfile, Credentials, Error,
    HandoffItem, HistoryItem, LoginSession, PickleClient, Room, SendMessageOptions,
    resolve_backend_endpoints,
};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::acp::{
    AcpAgent, AcpError, AvailableCommand, AvailableCommandInput, BoxFuture, ImplementationInfo,
    PermissionOption, PermissionOutcome, PlanEntry, PromptContext, SessionConfigOption,
    SessionConfigSelectOption, SessionHandle, SessionInfo, SessionSetup, StopReason,
};
use crate::converter;
use crate::format::{clean_pickle_text, unwrap_t3_prompt_envelope};
use crate::store::SessionStore;

const DEAD_CARD_STATES: &[&str] = &[
    "answered",
    "expired",
    "cancelled",
    "canceled",
    "resolved",
    "dismissed",
    "superseded",
];

const TERMINAL_HANDOFF_STATES: &[&str] = &[
    "done",
    "completed",
    "canceled",
    "cancelled",
    "failed",
    "error",
    "aborted",
    "expired",
];

const FAILED_HANDOFF_STATES: &[&str] = &["failed", "error", "aborted", "expired"];

#[derive(Clone, Debug)]
pub struct DriverConfig {
    pub store: SessionStore,
    pub base_url_override: Option<String>,
    pub turn_timeout: Duration,
    pub handoff_timeout: Duration,
    pub settle_quiet: Duration,
    pub subagent_settle_quiet: Duration,
    pub poll_interval: Duration,
    pub handoff_poll_interval: Duration,
}

impl DriverConfig {
    pub fn from_env(store: SessionStore) -> Self {
        let base_url_override = std::env::var("PICKLE_API_URL")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        Self {
            store,
            base_url_override,
            turn_timeout: Duration::from_secs(300),
            handoff_timeout: Duration::from_secs(1200),
            settle_quiet: Duration::from_secs(4),
            subagent_settle_quiet: Duration::from_secs(15),
            poll_interval: Duration::from_secs(2),
            handoff_poll_interval: Duration::from_secs(3),
        }
    }
}

struct DriverState {
    client: Option<PickleClient>,
    rooms: Vec<Room>,
    session_rooms: HashMap<String, String>,
    session_last_seq: HashMap<(String, String), i64>,
}

struct ActiveHandoff {
    tc_id: String,
    title: String,
    name: String,
    last_status_text: Option<String>,
    last_plan: Option<Vec<PlanEntry>>,
    missing_polls: u8,
    finished: bool,
}

pub struct PickleAcpDriver {
    config: DriverConfig,
    state: Arc<Mutex<DriverState>>,
}

impl PickleAcpDriver {
    pub fn new(config: DriverConfig) -> Self {
        Self {
            config,
            state: Arc::new(Mutex::new(DriverState {
                client: None,
                rooms: Vec::new(),
                session_rooms: HashMap::new(),
                session_last_seq: HashMap::new(),
            })),
        }
    }

    pub fn build_client(&self) -> Result<Option<PickleClient>, AcpError> {
        let env_session = std::env::var("PICKLE_SESSION_TOKEN")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        let env_access = std::env::var("PICKLE_ACCESS_TOKEN")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());

        let stored = self.config.store.load().map_err(|err| {
            AcpError::auth_required(format!(
                "Could not read local Pickle ACP session ({err}). Sign in again with `openpickle-acp login`."
            ))
        })?;

        let base_url = self
            .config
            .base_url_override
            .clone()
            .or_else(|| stored.as_ref().and_then(|s| s.base_url.clone()));
        let device_id = stored
            .as_ref()
            .map(|s| s.device_id.clone())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string().to_uppercase());

        let credentials = if let Some(token) = env_session {
            let store = self.config.store.clone();
            let dev = device_id.clone();
            let base = base_url.clone();
            let mut session = LoginSession::new(token, move |refresh| {
                store.save_rotation(
                    &refresh.login_session_token,
                    &refresh.login_session_jwt,
                    &refresh.expires_at,
                    &dev,
                    base.as_deref(),
                )
            });
            if let Some(jwt) = env_access {
                session = session.with_access_token(jwt);
            }
            Credentials::LoginSession(session)
        } else if let Some(jwt) = env_access {
            Credentials::AccessToken(jwt)
        } else if let Some(saved) = stored {
            let store = self.config.store.clone();
            let dev = saved.device_id.clone();
            let base = base_url.clone();
            let lock_store = store.clone();
            let lock_dev = dev.clone();
            let lock_base = base.clone();
            let mut session = LoginSession::new(saved.login_session_token, move |refresh| {
                store.save_rotation(
                    &refresh.login_session_token,
                    &refresh.login_session_jwt,
                    &refresh.expires_at,
                    &dev,
                    base.as_deref(),
                )
            })
            .with_external_locker(move || {
                lock_store.lock_for_refresh(lock_dev.clone(), lock_base.clone())
            });
            if let Some(jwt) = saved.access_token {
                session = session.with_access_token(jwt);
            }
            Credentials::LoginSession(session)
        } else {
            return Ok(None);
        };

        let client = PickleClient::new(ClientOptions {
            credentials,
            device_id: Some(device_id),
            profile: ClientProfile::from_env(),
            base_url,
            ..Default::default()
        })
        .map_err(|err| AcpError::internal(format!("Failed to initialize PickleClient: {err}")))?;
        Ok(Some(client))
    }

    async fn ensure_synced(&self) -> Result<(PickleClient, Vec<Room>), AcpError> {
        let client = {
            let mut st = self.state.lock().await;
            if let Some(existing) = &st.client {
                existing.clone()
            } else {
                let Some(created) = self.build_client()? else {
                    return Err(AcpError::auth_required(
                        "Pickle is not signed in. Use Settings -> Providers -> Sign in, or run `openpickle-acp login`.",
                    ));
                };
                st.client = Some(created.clone());
                created
            }
        };

        let synced = client.sync().await.map_err(map_pickle_error)?;
        let mut st = self.state.lock().await;
        st.rooms = synced.rooms.clone();
        Ok((client, synced.rooms))
    }

    fn available_commands() -> Vec<AvailableCommand> {
        vec![
            AvailableCommand {
                name: "status".into(),
                description: "Show Pickle account, room, and character status".into(),
                input: None,
            },
            AvailableCommand {
                name: "rooms".into(),
                description: "List all synced Pickle rooms".into(),
                input: None,
            },
            AvailableCommand {
                name: "handoffs".into(),
                description: "List active and recent Pickle tasks & phone calls".into(),
                input: None,
            },
            AvailableCommand {
                name: "search".into(),
                description: "Search Pickle messages".into(),
                input: Some(AvailableCommandInput {
                    hint: "query".into(),
                }),
            },
            AvailableCommand {
                name: "history".into(),
                description: "Show recent messages from the active room".into(),
                input: None,
            },
            AvailableCommand {
                name: "doctor".into(),
                description: "Check Pickle backend endpoint resolver and build health".into(),
                input: None,
            },
        ]
    }

    fn room_label(room: &Room) -> String {
        let short_id = |id: &str| -> String { id.chars().take(8).collect() };
        let base = if !room.title.trim().is_empty() {
            room.title.trim().to_owned()
        } else if let Some(peer) = &room.peer {
            let char_name = peer.character_name.trim();
            let disp_name = peer.display_name.trim();
            let handle = peer.handle.trim();
            if !char_name.is_empty() && !disp_name.is_empty() && char_name != disp_name {
                format!("{char_name} ({disp_name})")
            } else if !char_name.is_empty() {
                char_name.to_owned()
            } else if !disp_name.is_empty() {
                disp_name.to_owned()
            } else if !handle.is_empty() {
                format!("@{handle}")
            } else if !room.kind.is_empty() {
                format!("{} ({})", room.kind, short_id(&room.room_id))
            } else {
                room.room_id.clone()
            }
        } else if room.kind == "character" {
            "Pickle".to_owned()
        } else if !room.kind.is_empty() {
            format!("{} ({})", room.kind, short_id(&room.room_id))
        } else {
            room.room_id.clone()
        };
        if room.kind == "character" {
            format!("{base} (Main)")
        } else {
            base
        }
    }

    fn build_config_options(rooms: &[Room], selected_room_id: &str) -> Vec<SessionConfigOption> {
        let mut opts: Vec<SessionConfigSelectOption> = rooms
            .iter()
            .filter(|r| !r.observer)
            .map(|r| SessionConfigSelectOption {
                value: r.room_id.clone(),
                name: Self::room_label(r),
                description: Some(format!("kind: {}", r.kind)),
            })
            .collect();
        if opts.is_empty() {
            opts.push(SessionConfigSelectOption {
                value: selected_room_id.to_owned(),
                name: "Pickle Character".into(),
                description: Some("Main room".into()),
            });
        }
        let current_value = if opts.iter().any(|o| o.value == selected_room_id) {
            selected_room_id.to_owned()
        } else {
            opts[0].value.clone()
        };
        vec![SessionConfigOption {
            id: "model".into(),
            name: "Pickle Room".into(),
            description: Some("Select which Pickle conversation room to message".into()),
            category: Some("model".into()),
            option_type: "select".into(),
            current_value,
            options: opts,
        }]
    }

    async fn resolve_room_id(&self, session_id: &str, rooms: &[Room]) -> String {
        if let Some(mapped) = self.state.lock().await.session_rooms.get(session_id) {
            return mapped.clone();
        }
        if let Some(rest) = session_id.strip_prefix("pickle:")
            && let Some(exact) = rooms
                .iter()
                .find(|r| r.room_id == rest || rest.starts_with(&format!("{}:", r.room_id)))
        {
            return exact.room_id.clone();
        }
        rooms
            .iter()
            .find(|r| r.kind == "character" && !r.observer)
            .or_else(|| rooms.iter().find(|r| !r.observer))
            .or_else(|| rooms.first())
            .map(|r| r.room_id.clone())
            .unwrap_or_default()
    }

    async fn handle_slash_command(
        &self,
        client: &PickleClient,
        room_id: &str,
        user_text: &str,
        ctx: &PromptContext,
    ) -> Result<bool, AcpError> {
        let trimmed = user_text.trim();
        let Some(without_slash) = trimmed.strip_prefix('/') else {
            return Ok(false);
        };
        let mut parts = without_slash.splitn(2, char::is_whitespace);
        let cmd = parts.next().unwrap_or("").to_ascii_lowercase();
        let arg = parts.next().unwrap_or("").trim();

        match cmd.as_str() {
            "status" => {
                let synced = client.sync().await.map_err(map_pickle_error)?;
                let character = client.get_character().await.ok();
                let mut lines = vec![
                    format!(
                        "**OpenPickle ACP Connected** (`{}`)",
                        self.config
                            .base_url_override
                            .as_deref()
                            .unwrap_or(openpickle_api::DEFAULT_BASE_URL)
                    ),
                    format!("- Active Room: `{room_id}`"),
                    format!("- Synced Rooms: {}", synced.rooms.len()),
                    format!(
                        "- Client Build: `{}` (`v{}`)",
                        client.profile().app_build,
                        client.profile().app_version
                    ),
                ];
                if let Some(ch) = character {
                    lines.push(format!(
                        "- Character: **{}** (Lv.{}, Energy {}%, Jellies {})",
                        ch.name, ch.status.level, ch.status.energy_pct, ch.status.jelly_count
                    ));
                }
                ctx.handle.send_text(&lines.join("\n"), None);
                Ok(true)
            }
            "rooms" => {
                let (_, rooms) = self.ensure_synced().await?;
                let lines: Vec<String> = rooms
                    .iter()
                    .map(|r| {
                        let access = if r.observer { ", read-only" } else { "" };
                        format!(
                            "- `{}` · **{}** (kind={}, unread={}{})",
                            r.room_id,
                            Self::room_label(r),
                            r.kind,
                            r.unread,
                            access
                        )
                    })
                    .collect();
                let reply = if lines.is_empty() {
                    "No rooms found.".to_owned()
                } else {
                    lines.join("\n")
                };
                ctx.handle.send_text(&reply, None);
                Ok(true)
            }
            "handoffs" => {
                let screen = client.get_handoffs().await.map_err(map_pickle_error)?;
                let mut lines = vec![format!(
                    "**Pickle Handoffs** (active: {}, recent: {})",
                    screen.active_count, screen.recent_count
                )];
                for item in screen
                    .active_items
                    .iter()
                    .chain(screen.recent_items.iter())
                    .take(10)
                {
                    lines.push(format!(
                        "- [{}] **{}** (`{}`){}",
                        item.state,
                        item.title,
                        item.name,
                        item.subtitle
                            .as_deref()
                            .map(|s| format!(" — {s}"))
                            .unwrap_or_default()
                    ));
                }
                ctx.handle.send_text(&lines.join("\n"), None);
                Ok(true)
            }
            "search" => {
                if arg.is_empty() {
                    ctx.handle.send_text("Usage: `/search <query>`", None);
                    return Ok(true);
                }
                let res = client
                    .search_messages(arg)
                    .await
                    .map_err(map_pickle_error)?;
                let lines: Vec<String> = res
                    .items
                    .iter()
                    .take(15)
                    .map(|item| {
                        let snippet: String =
                            item.segments.iter().map(|s| s.text.as_str()).collect();
                        format!("- #{} ({}) {}", item.seq, item.date_label, snippet.trim())
                    })
                    .collect();
                let reply = if lines.is_empty() {
                    "No matching messages.".to_owned()
                } else {
                    lines.join("\n")
                };
                ctx.handle.send_text(&reply, None);
                Ok(true)
            }
            "history" => {
                let history = client
                    .get_history(room_id)
                    .await
                    .map_err(map_pickle_error)?;
                let start = history.messages.len().saturating_sub(10);
                let lines: Vec<String> = history.messages[start..]
                    .iter()
                    .filter_map(|item| {
                        let text = clean_pickle_text(item.text.as_deref().unwrap_or(""));
                        if text.is_empty() {
                            None
                        } else {
                            Some(format!("**{}**: {text}", item.role))
                        }
                    })
                    .collect();
                let reply = if lines.is_empty() {
                    "No recent messages.".to_owned()
                } else {
                    lines.join("\n\n")
                };
                ctx.handle.send_text(&reply, None);
                Ok(true)
            }
            "doctor" => {
                let mut lines = vec![format!(
                    "- Client Profile: `v{}` build `{}`",
                    client.profile().app_version,
                    client.profile().app_build
                )];
                match resolve_backend_endpoints(None).await {
                    Ok(ep) => {
                        lines.push(format!(
                            "- Resolver: OK (`released_build={}`, `character_api={}`)",
                            ep.released_build.as_deref().unwrap_or("unknown"),
                            ep.character_api.as_deref().unwrap_or("default")
                        ));
                    }
                    Err(err) => {
                        lines.push(format!("- Resolver: unreachable ({err})"));
                    }
                }
                ctx.handle.send_text(&lines.join("\n"), None);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn handle_agent_request(
        &self,
        client: &PickleClient,
        room_id: &str,
        request_id: &str,
        req: &AgentRequest,
        handle: &SessionHandle,
    ) {
        let question = clean_pickle_text(req.question.as_deref().unwrap_or(""));
        let service = req.service.as_deref().or(req.site.as_deref()).unwrap_or("");

        match req.kind.as_str() {
            "choice" => {
                let Some(raw_opts) = req.options.as_ref().filter(|o| !o.is_empty()) else {
                    if !question.is_empty() {
                        handle.send_text(&format!("\n\n> **Pickle asks:** {question}"), None);
                    }
                    return;
                };
                // Put recommended option first when provided.
                let mut indexed: Vec<(usize, &openpickle_api::RequestOption)> =
                    raw_opts.iter().enumerate().collect();
                if let Some(rec) = req.recommended.and_then(|r| usize::try_from(r).ok())
                    && rec < indexed.len()
                {
                    let item = indexed.remove(rec);
                    indexed.insert(0, item);
                }
                let perm_options: Vec<PermissionOption> = indexed
                    .iter()
                    .take(4)
                    .map(|(orig_idx, opt)| {
                        let is_rec = req.recommended == Some(*orig_idx as i64);
                        let label = clean_pickle_text(&opt.label);
                        PermissionOption {
                            option_id: opt.id.clone(),
                            name: if is_rec {
                                format!("{label} (Recommended)")
                            } else {
                                label
                            },
                            kind: "allow_once".into(),
                        }
                    })
                    .collect();

                let title = if question.is_empty() {
                    "Pickle asks you to choose an option".to_owned()
                } else {
                    question.clone()
                };
                let outcome = handle
                    .request_permission(
                        &format!("pickle-req-{request_id}"),
                        &title,
                        Some(json!({ "kind": "choice", "requestId": request_id })),
                        perm_options,
                    )
                    .await;
                if let PermissionOutcome::Selected { option_id } = outcome {
                    let answer = ChatRequestAnswer::option(option_id.clone());
                    if client
                        .answer_chat_request(request_id, &answer)
                        .await
                        .is_err()
                    {
                        // Fallback to plain-text reply (piratetalk/oheasy pattern).
                        let chosen_label = raw_opts
                            .iter()
                            .find(|o| o.id == option_id)
                            .map(|o| clean_pickle_text(&o.label))
                            .unwrap_or(option_id);
                        let _ = client
                            .send_message(room_id, &chosen_label, SendMessageOptions::default())
                            .await;
                    }
                }
            }
            "card" => {
                // High-risk confirmation (payment, outbound message, phone call, account change).
                // Never auto-approve: always request explicit human permission in T3 Code.
                let title = if question.is_empty() {
                    "Pickle requests confirmation before acting".to_owned()
                } else {
                    question.clone()
                };
                let outcome = handle
                    .request_permission(
                        &format!("pickle-card-{request_id}"),
                        &title,
                        Some(json!({
                            "kind": "card",
                            "service": service,
                            "requestId": request_id,
                        })),
                        vec![
                            PermissionOption {
                                option_id: "approve".into(),
                                name: "Approve".into(),
                                kind: "allow_once".into(),
                            },
                            PermissionOption {
                                option_id: "cancel".into(),
                                name: "Deny / Cancel".into(),
                                kind: "reject_once".into(),
                            },
                        ],
                    )
                    .await;
                let action = match outcome {
                    PermissionOutcome::Selected { option_id } => option_id,
                    PermissionOutcome::Cancelled => "cancel".into(),
                };
                let answer = ChatRequestAnswer::action(action.clone());
                if client
                    .answer_chat_request(request_id, &answer)
                    .await
                    .is_err()
                {
                    let fallback = if action == "approve" {
                        "승인"
                    } else {
                        "취소"
                    };
                    let _ = client
                        .send_message(room_id, fallback, SendMessageOptions::default())
                        .await;
                }
            }
            "login" => {
                let target = if service.is_empty() {
                    "the requested site"
                } else {
                    service
                };
                let mut note = format!(
                    "\n\n> **Login required ({target})**: T3 Code cannot render Pickle's native login/vault window directly. Please complete sign-in inside the Pickle phone app (never paste passwords in chat), then send a follow-up message."
                );
                let live_url = client
                    .get_chat_request_live_view(request_id)
                    .await
                    .ok()
                    .and_then(|live| extract_live_view_url(&live).map(str::to_owned));
                if let Some(url) = live_url.as_deref() {
                    note.push_str(&format!("\n> Live view: {url}"));
                }
                handle.send_text(&note, None);
                if let Some(url) = live_url.as_deref() {
                    converter::emit_live_view_link(
                        handle,
                        url,
                        "login",
                        &format!("Login live view ({target})"),
                        Some(request_id),
                    );
                }
            }
            "browser" => {
                let mut note = String::from(
                    "\n\n> **Browser handoff requested**: T3 Code cannot render Pickle's interactive browser sheet directly. Please complete the browser step inside the Pickle phone app.",
                );
                let live_url = client
                    .get_chat_request_live_view(request_id)
                    .await
                    .ok()
                    .and_then(|live| extract_live_view_url(&live).map(str::to_owned));
                if let Some(url) = live_url.as_deref() {
                    note.push_str(&format!("\n> Live view: {url}"));
                }
                handle.send_text(&note, None);
                if let Some(url) = live_url.as_deref() {
                    converter::emit_live_view_link(
                        handle,
                        url,
                        "browser",
                        "Pickle browser live view",
                        Some(request_id),
                    );
                }
            }
            "otp" => {
                let target = if service.is_empty() {
                    "verification"
                } else {
                    service
                };
                let prompt = if question.is_empty() {
                    format!(
                        "Enter the {target} verification code in your next reply here, or enter it in the Pickle phone app."
                    )
                } else {
                    format!(
                        "{question} *(T3 Code does not render Pickle's popup input card — reply with the code here or enter it in the Pickle phone app.)*"
                    )
                };
                handle.send_text(
                    &format!("\n\n> **OTP requested ({target})**: {prompt}"),
                    None,
                );
            }
            other => {
                let msg = if question.is_empty() {
                    format!("Pickle requested interactive input (`{other}`). Check the Pickle app.")
                } else {
                    format!("Pickle ({other}): {question}")
                };
                handle.send_text(&format!("\n\n> {msg}"), None);
            }
        }
    }
}

fn extract_live_view_url(live: &Value) -> Option<&str> {
    ["url", "live_view_url", "liveUrl", "browser_url"]
        .into_iter()
        .find_map(|key| live.get(key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn is_card_dead(item: &HistoryItem, card_states: &[CardState]) -> bool {
    if let Some(state) = item.state.as_deref()
        && DEAD_CARD_STATES.contains(&state.to_ascii_lowercase().as_str())
    {
        return true;
    }
    card_states.iter().any(|cs| {
        (cs.id == item.id || cs.seq == item.seq)
            && DEAD_CARD_STATES.contains(&cs.state.to_ascii_lowercase().as_str())
    })
}

fn map_pickle_error(err: Error) -> AcpError {
    if let Some(api) = err.api() {
        if api.is_account_suspended() {
            return AcpError::internal(
                "Pickle account is suspended (403 account_suspended). Do not retry; check your account status in the Pickle app.",
            );
        }
        if api.is_cdn_forbidden() {
            return AcpError::internal(
                "Pickle CDN rejected the client build header (CloudFront HTML 403). Run `openpickle-acp doctor` or override PICKLE_APP_BUILD.",
            );
        }
        if api.is_session_not_found() || api.status == 401 || api.status == 403 {
            return AcpError::auth_required(format!(
                "Pickle authentication expired or invalid ({}). Sign in again with `openpickle-acp login`.",
                api.detail.as_deref().unwrap_or("unauthorized")
            ));
        }
    }
    if matches!(err, Error::SignedOut) {
        return AcpError::auth_required(
            "Pickle is not signed in. Use Settings -> Providers -> Sign in, or run `openpickle-acp login`.",
        );
    }
    AcpError::internal(err.to_string())
}

impl AcpAgent for PickleAcpDriver {
    fn info(&self) -> ImplementationInfo {
        ImplementationInfo {
            name: "openpickle-acp".into(),
            title: Some("Pickle (피클)".into()),
            version: env!("CARGO_PKG_VERSION").into(),
        }
    }

    fn capabilities(&self) -> Value {
        json!({
            "loadSession": true,
            "promptCapabilities": {
                "image": true,
                "audio": false,
                "embeddedContext": true,
            },
            "sessionCapabilities": {
                "list": {},
                "resume": {},
            },
            "auth": {
                "logout": {},
            },
        })
    }

    fn auth_methods(&self) -> Vec<Value> {
        vec![
            json!({
                "type": "terminal",
                "id": "pickle-passkey",
                "name": "Passkey Sign-in (iPhone QR / FIDO2 key)",
                "description": "Sign in with a Passkey (iPhone caBLE QR code or USB FIDO2 key) added from Pickle iOS → 계정 보호 → 패스키 추가. Experimental: Pickle stores those passkeys on its own backend (api/login-sessions/passkey-options), not as credentials this client can verify, so the sign-in may not complete.",
                "args": ["login", "--method", "passkey"],
            }),
            json!({
                "type": "terminal",
                "id": "pickle-kakao",
                "name": "Kakao OAuth Sign-in",
                "description": "Sign in to Pickle using Kakao OAuth PKCE (supports Omarchy/Linux browser callback).",
                "args": ["login", "--method", "kakao"],
            }),
            json!({
                "type": "terminal",
                "id": "pickle-google",
                "name": "Google Sign-in",
                "description": "Sign in to Pickle with your Google Account via Stytch PKCE OAuth.",
                "args": ["login", "--method", "google"],
            }),
            json!({
                "type": "terminal",
                "id": "pickle-sms",
                "name": "Phone SMS Sign-in",
                "description": "Sign in to Pickle via 6-digit SMS code (keeps your phone and desktop app signed in).",
                "args": ["login", "--method", "sms"],
            }),
            json!({
                "type": "terminal",
                "id": "pickle-apple",
                "name": "Apple Web Sign-in (Experimental)",
                "description": "Attempt Apple Web OAuth (currently blocked by Pickle's Apple Return URL configuration; prefer Passkey Sign-in for Apple accounts).",
                "args": ["login", "--method", "apple"],
            }),
            json!({
                "type": "env_var",
                "id": "pickle-token",
                "name": "Pickle Token",
                "description": "Supply PICKLE_SESSION_TOKEN (ls_...) or PICKLE_ACCESS_TOKEN directly.",
                "vars": [
                    { "name": "PICKLE_SESSION_TOKEN", "label": "Login session token (ls_...)" },
                    { "name": "PICKLE_ACCESS_TOKEN", "label": "Access token JWT (optional, 5m)" },
                ],
            }),
        ]
    }

    fn is_authenticated(&self) -> BoxFuture<'_, bool> {
        Box::pin(async move { self.ensure_synced().await.is_ok() })
    }

    fn logout(&self) -> BoxFuture<'_, Result<(), AcpError>> {
        Box::pin(async move {
            self.config
                .store
                .clear()
                .map_err(|err| AcpError::internal(format!("Failed to clear session: {err}")))?;
            let mut st = self.state.lock().await;
            st.client = None;
            st.rooms.clear();
            Ok(())
        })
    }

    fn create_session(&self, _cwd: String) -> BoxFuture<'_, Result<SessionSetup, AcpError>> {
        Box::pin(async move {
            let (_, rooms) = self.ensure_synced().await?;
            let primary = rooms
                .iter()
                .find(|r| r.kind == "character" && !r.observer)
                .or_else(|| rooms.iter().find(|r| !r.observer))
                .or_else(|| rooms.first())
                .ok_or_else(|| AcpError::internal("No Pickle rooms found for this account."))?;
            let session_id = format!(
                "pickle:{}:{}",
                primary.room_id,
                &uuid::Uuid::new_v4().to_string()[..8]
            );
            {
                let mut st = self.state.lock().await;
                st.session_rooms
                    .insert(session_id.clone(), primary.room_id.clone());
                st.session_last_seq.insert(
                    (session_id.clone(), primary.room_id.clone()),
                    primary.last_seq,
                );
            }
            Ok(SessionSetup {
                session_id,
                config_options: Self::build_config_options(&rooms, &primary.room_id),
                available_commands: Self::available_commands(),
            })
        })
    }

    fn list_sessions(&self, cwd: String) -> BoxFuture<'_, Result<Vec<SessionInfo>, AcpError>> {
        Box::pin(async move {
            let (_, rooms) = self.ensure_synced().await?;
            Ok(rooms
                .iter()
                .map(|r| SessionInfo {
                    session_id: format!("pickle:{}", r.room_id),
                    cwd: cwd.clone(),
                    title: Some(format!("Pickle · {}", Self::room_label(r))),
                    updated_at: (!r.last_event_at.is_empty()).then(|| r.last_event_at.clone()),
                })
                .collect())
        })
    }

    fn load_session(
        &self,
        session_id: String,
        _cwd: String,
        handle: SessionHandle,
    ) -> BoxFuture<'_, Result<SessionSetup, AcpError>> {
        Box::pin(async move {
            let (client, rooms) = self.ensure_synced().await?;
            let room_id = self.resolve_room_id(&session_id, &rooms).await;
            let room_seq = rooms
                .iter()
                .find(|r| r.room_id == room_id)
                .map(|r| r.last_seq)
                .unwrap_or(0);
            let mut max_seq = room_seq;

            if let Some(room) = rooms.iter().find(|r| r.room_id == room_id) {
                let label = Self::room_label(room);
                handle.send_session_info(Some(&label), None);
            }

            if let Ok(history) = client.get_history(&room_id).await {
                max_seq = max_seq.max(history.head_seq);
                let start = history.messages.len().saturating_sub(20);
                for item in &history.messages[start..] {
                    max_seq = max_seq.max(item.seq);
                    let body = converter::render_pickle_message(
                        item.text.as_deref().unwrap_or(""),
                        item.app_references.as_ref(),
                    );
                    let text = match item
                        .reply_to
                        .as_ref()
                        .and_then(converter::format_reply_quote)
                    {
                        Some(quote) if !body.is_empty() => format!("{quote}\n\n{body}"),
                        Some(quote) => quote,
                        None => body,
                    };
                    if item.role == "user" {
                        if !text.is_empty() {
                            handle.send_user_text(&text, Some(&item.id));
                        }
                    } else if item.role == "assistant" {
                        if !text.is_empty() {
                            handle.send_text(&text, Some(&item.id));
                        }
                        converter::emit_history_attachments(item, &handle, Some(&item.id));
                    }
                }
            }

            {
                let mut st = self.state.lock().await;
                st.session_rooms.insert(session_id.clone(), room_id.clone());
                st.session_last_seq
                    .insert((session_id.clone(), room_id.clone()), max_seq);
            }

            Ok(SessionSetup {
                session_id,
                config_options: Self::build_config_options(&rooms, &room_id),
                available_commands: Self::available_commands(),
            })
        })
    }

    fn set_config_option(
        &self,
        session_id: String,
        config_id: String,
        value: String,
    ) -> BoxFuture<'_, Result<Vec<SessionConfigOption>, AcpError>> {
        Box::pin(async move {
            let mut st = self.state.lock().await;
            if config_id == "model" {
                st.session_rooms.insert(session_id.clone(), value.clone());
                if let Some(room) = st.rooms.iter().find(|r| r.room_id == value) {
                    let seq = room.last_seq;
                    st.session_last_seq
                        .entry((session_id.clone(), value.clone()))
                        .or_insert(seq);
                }
            }
            let current = st
                .session_rooms
                .get(&session_id)
                .cloned()
                .or_else(|| st.rooms.first().map(|r| r.room_id.clone()))
                .unwrap_or(value);
            Ok(Self::build_config_options(&st.rooms, &current))
        })
    }

    fn prompt(&self, mut ctx: PromptContext) -> BoxFuture<'_, Result<StopReason, AcpError>> {
        Box::pin(async move {
            let (client, rooms) = self.ensure_synced().await?;
            let session_id = ctx.handle.session_id().to_owned();
            let room_id = self.resolve_room_id(&session_id, &rooms).await;
            if room_id.is_empty() {
                ctx.handle.send_text("No Pickle room available.", None);
                return Ok(StopReason::EndTurn);
            }

            let user_text = unwrap_t3_prompt_envelope(&ctx.text);
            if self
                .handle_slash_command(&client, &room_id, &user_text, &ctx)
                .await?
            {
                return Ok(StopReason::EndTurn);
            }

            let room_meta = rooms.iter().find(|r| r.room_id == room_id);
            if let Some(room) = room_meta
                && room.observer
            {
                let label = Self::room_label(room);
                ctx.handle.send_text(
                    &format!(
                        "This Pickle room (**{label}**) is read-only (`observer=true`: your character chatting with a friend's character). Switch the room selector to your main Pickle character room to send messages."
                    ),
                    None,
                );
                return Ok(StopReason::EndTurn);
            }
            let current_room_seq = room_meta.map(|r| r.last_seq).unwrap_or(0);
            let is_primary_character_room = room_meta.is_none_or(|r| r.kind == "character");

            let prev_session_seq = self
                .state
                .lock()
                .await
                .session_last_seq
                .get(&(session_id.clone(), room_id.clone()))
                .copied();

            let mut emitted_by_msg: HashMap<String, String> = HashMap::new();
            let mut handled_requests: HashSet<String> = HashSet::new();
            let mut seen_subagents: HashSet<String> = HashSet::new();
            let mut last_seq = prev_session_seq.unwrap_or(current_room_seq);

            // Catch up any messages that arrived while idle (post-call transcripts, delayed
            // handoff summaries, proactive alerts, or messages from the Pickle mobile app).
            if let Some(prev_seq) = prev_session_seq
                && current_room_seq > prev_seq
            {
                let (caught_up_seq, _) = self
                    .drain_history_delta_once(
                        &client,
                        &room_id,
                        prev_seq,
                        &ctx.handle,
                        &mut emitted_by_msg,
                        &mut handled_requests,
                        &mut seen_subagents,
                        true,
                    )
                    .await;
                last_seq = last_seq.max(caught_up_seq).max(current_room_seq);
            } else {
                last_seq = last_seq.max(current_room_seq);
            }
            let turn_start_seq = last_seq;
            let mut delta_cursor = turn_start_seq;

            // Upload any inline ACP image attachments first.
            let mut attachments = Vec::new();
            for (idx, img) in ctx.images.iter().enumerate() {
                let bytes = STANDARD.decode(&img.data).map_err(|err| {
                    AcpError::invalid_params(format!("Invalid base64 image: {err}"))
                })?;
                let ext = img.mime_type.split('/').nth(1).unwrap_or("png");
                let filename = format!("image-{}.{ext}", idx + 1);
                let file = AttachmentFile::new(&filename, bytes).map_err(|err| {
                    AcpError::invalid_params(format!("Invalid image attachment: {err}"))
                })?;
                let upload_id = uuid::Uuid::new_v4().to_string();
                let uploaded = client
                    .upload_attachment(&file, &upload_id)
                    .await
                    .map_err(map_pickle_error)?;
                if !uploaded.reference.is_empty() {
                    attachments.push(uploaded.reference);
                }
            }

            // Open SSE stream BEFORE sending the message so no early frames are missed.
            let mut sse_stream: Option<
                std::pin::Pin<
                    Box<
                        dyn futures_util::Stream<Item = openpickle_api::Result<PickleEvent>> + Send,
                    >,
                >,
            > = client.events().await.ok().map(|s| Box::pin(s) as _);

            client
                .send_message(
                    &room_id,
                    &user_text,
                    SendMessageOptions {
                        attachments,
                        ..Default::default()
                    },
                )
                .await
                .map_err(map_pickle_error)?;

            let mut activity_tool_calls: HashSet<String> = HashSet::new();
            let mut pending_handoffs: HashMap<String, ActiveHandoff> = HashMap::new();
            let mut last_thought_label: Option<String> = None;
            let mut received_any_assistant = false;
            let mut saw_subagent = false;
            let mut subagent_max_seq: i64 = turn_start_seq;
            let mut post_handoff_assistant_received = false;
            let mut responder_finished = false;
            let mut quiet_deadline: Option<Instant> = None;

            let turn_started_at = Instant::now();
            let base_deadline = turn_started_at + self.config.turn_timeout;
            let handoff_deadline = turn_started_at + self.config.handoff_timeout;
            let mut next_handoff_poll = Instant::now() + self.config.handoff_poll_interval;
            let mut next_delta_poll = Instant::now() + self.config.poll_interval;
            let mut next_sse_reconnect: Option<Instant> = None;

            if sse_stream.is_some() {
                loop {
                    if *ctx.cancel.borrow() {
                        break;
                    }
                    let now = Instant::now();
                    let active_handoffs = pending_handoffs.values().any(|h| !h.finished);
                    let effective_deadline = if active_handoffs {
                        handoff_deadline
                    } else {
                        base_deadline
                    };
                    if now >= effective_deadline {
                        break;
                    }

                    let mut next_wake = effective_deadline;
                    if !active_handoffs
                        && let Some(q) = quiet_deadline
                        && q < next_wake
                    {
                        next_wake = q;
                    }
                    if active_handoffs && next_handoff_poll < next_wake {
                        next_wake = next_handoff_poll;
                    }
                    if (sse_stream.is_none()
                        || (saw_subagent && !active_handoffs && !post_handoff_assistant_received))
                        && next_delta_poll < next_wake
                    {
                        next_wake = next_delta_poll;
                    }
                    if let Some(rc) = next_sse_reconnect
                        && rc < next_wake
                    {
                        next_wake = rc;
                    }
                    let sleep_dur = next_wake.saturating_duration_since(now);

                    let next_sse_fut = async {
                        match sse_stream.as_mut() {
                            Some(s) => Some(s.next().await),
                            None => std::future::pending().await,
                        }
                    };

                    tokio::select! {
                        biased;
                        changed = ctx.cancel.changed() => {
                            if changed.is_ok() && *ctx.cancel.borrow() {
                                break;
                            }
                        }
                        _ = tokio::time::sleep(sleep_dur) => {
                            let now = Instant::now();

                            // Reconnect SSE if it dropped mid-turn or mid-handoff.
                            if let Some(rc) = next_sse_reconnect
                                && now >= rc
                            {
                                next_sse_reconnect = None;
                                if let Ok(s) = client.events().await {
                                    sse_stream = Some(Box::pin(s) as _);
                                } else {
                                    next_sse_reconnect = Some(now + self.config.poll_interval);
                                }
                            }

                            // Poll active handoffs (phone calls, background tasks) for live status & completion.
                            if pending_handoffs.values().any(|h| !h.finished) && now >= next_handoff_poll {
                                let newly_finished = self
                                    .poll_active_handoffs(&client, &mut pending_handoffs, &ctx.handle)
                                    .await;
                                next_handoff_poll = Instant::now() + self.config.handoff_poll_interval;
                                if newly_finished && !pending_handoffs.values().any(|h| !h.finished) {
                                    let (new_seq, got_asst) = self
                                        .drain_history_delta_once(
                                            &client,
                                            &room_id,
                                            delta_cursor,
                                            &ctx.handle,
                                            &mut emitted_by_msg,
                                            &mut handled_requests,
                                            &mut seen_subagents,
                                            false,
                                        )
                                        .await;
                                    delta_cursor = delta_cursor.max(new_seq);
                                    if new_seq > last_seq {
                                        last_seq = new_seq;
                                    }
                                    if got_asst {
                                        received_any_assistant = true;
                                        if last_seq > subagent_max_seq {
                                            post_handoff_assistant_received = true;
                                        }
                                    }
                                    let settle = if post_handoff_assistant_received {
                                        self.config.settle_quiet
                                    } else {
                                        self.config.subagent_settle_quiet
                                    };
                                    quiet_deadline = Some(Instant::now() + settle);
                                    next_delta_poll = Instant::now() + self.config.poll_interval;
                                }
                            }

                            // Poll history delta while waiting for post-handoff summary or while SSE is disconnected.
                            let still_active_handoffs = pending_handoffs.values().any(|h| !h.finished);
                            if (sse_stream.is_none()
                                || (saw_subagent && !still_active_handoffs && !post_handoff_assistant_received))
                                && now >= next_delta_poll
                            {
                                let (new_seq, got_asst) = self
                                    .drain_history_delta_once(
                                        &client,
                                        &room_id,
                                        delta_cursor,
                                        &ctx.handle,
                                        &mut emitted_by_msg,
                                        &mut handled_requests,
                                        &mut seen_subagents,
                                        false,
                                    )
                                    .await;
                                if new_seq > delta_cursor {
                                    delta_cursor = new_seq;
                                }
                                if new_seq > last_seq {
                                    last_seq = new_seq;
                                }
                                if got_asst {
                                    received_any_assistant = true;
                                    if saw_subagent && last_seq > subagent_max_seq {
                                        post_handoff_assistant_received = true;
                                    }
                                    if !still_active_handoffs {
                                        quiet_deadline = Some(Instant::now() + self.config.settle_quiet);
                                    }
                                }
                                next_delta_poll = Instant::now() + self.config.poll_interval;
                            }

                            let still_active_handoffs = pending_handoffs.values().any(|h| !h.finished);
                            if !still_active_handoffs
                                && let Some(q) = quiet_deadline
                                && Instant::now() >= q
                                && received_any_assistant
                            {
                                break;
                            }
                            if Instant::now() >= effective_deadline {
                                break;
                            }
                        }
                        maybe_item = next_sse_fut => {
                            let Some(item) = maybe_item else { continue };
                            let ev = match item {
                                Some(Ok(ev)) => ev,
                                None | Some(Err(_)) => {
                                    // SSE closed or errored. If turn is already settled, exit cleanly;
                                    // otherwise catch up via delta and reconnect while handoffs/reply finish.
                                    sse_stream = None;
                                    let still_active = pending_handoffs.values().any(|h| !h.finished);
                                    if !still_active
                                        && received_any_assistant
                                        && (responder_finished || !saw_subagent)
                                    {
                                        break;
                                    }
                                    let (new_seq, got_asst) = self
                                        .drain_history_delta_once(
                                            &client,
                                            &room_id,
                                            delta_cursor,
                                            &ctx.handle,
                                            &mut emitted_by_msg,
                                            &mut handled_requests,
                                            &mut seen_subagents,
                                            false,
                                        )
                                        .await;
                                    delta_cursor = delta_cursor.max(new_seq);
                                    if new_seq > last_seq {
                                        last_seq = new_seq;
                                    }
                                    if got_asst {
                                        received_any_assistant = true;
                                        if saw_subagent && last_seq > subagent_max_seq {
                                            post_handoff_assistant_received = true;
                                        }
                                        if !still_active {
                                            quiet_deadline = Some(Instant::now() + self.config.settle_quiet);
                                        }
                                    }
                                    if !still_active && !saw_subagent && !received_any_assistant {
                                        // Fall through to poll_history_delta fallback below.
                                        break;
                                    }
                                    next_sse_reconnect = Some(Instant::now() + self.config.poll_interval);
                                    next_delta_poll = Instant::now() + self.config.poll_interval;
                                    continue;
                                }
                            };

                            match ev {
                                PickleEvent::Chat(ChatEvent::Activity { state, label, .. })
                                    if is_primary_character_room =>
                                {
                                    let clean_label = label
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty());
                                    if state == "thinking" {
                                        let thought = clean_label.unwrap_or("Thinking...");
                                        if last_thought_label.as_deref() != Some(thought) {
                                            ctx.handle.send_thought(&format!("{thought}\n"));
                                            last_thought_label = Some(thought.to_owned());
                                        }
                                    } else if state == "tool"
                                        && let Some(text_label) = clean_label
                                    {
                                        last_thought_label = None;
                                        let tc_id = format!("pickle-act-{text_label}");
                                        if activity_tool_calls.insert(tc_id.clone()) {
                                            ctx.handle.send_tool_call(
                                                &tc_id,
                                                text_label,
                                                "in_progress",
                                                None,
                                            );
                                        }
                                    }
                                    if received_any_assistant
                                        && !pending_handoffs.values().any(|h| !h.finished)
                                    {
                                        let q = if saw_subagent && !post_handoff_assistant_received {
                                            self.config.subagent_settle_quiet
                                        } else {
                                            self.config.settle_quiet
                                        };
                                        quiet_deadline = Some(Instant::now() + q);
                                    }
                                }
                                PickleEvent::Chat(ChatEvent::AssistantPartial { id, text, .. })
                                    if is_primary_character_room =>
                                {
                                    last_thought_label = None;
                                    emit_delta(
                                        &ctx.handle,
                                        &mut emitted_by_msg,
                                        &mut received_any_assistant,
                                        &id,
                                        &text,
                                    );
                                    if !pending_handoffs.values().any(|h| !h.finished) {
                                        let q = if saw_subagent && !post_handoff_assistant_received {
                                            self.config.subagent_settle_quiet
                                        } else {
                                            self.config.settle_quiet
                                        };
                                        quiet_deadline = Some(Instant::now() + q);
                                    }
                                }
                                PickleEvent::Chat(ChatEvent::Assistant { id, text, seq, .. })
                                    if is_primary_character_room =>
                                {
                                    last_thought_label = None;
                                    last_seq = last_seq.max(seq);
                                    for tc_id in activity_tool_calls.drain() {
                                        ctx.handle.update_tool_call(&tc_id, "completed", None);
                                    }
                                    emit_delta(
                                        &ctx.handle,
                                        &mut emitted_by_msg,
                                        &mut received_any_assistant,
                                        &id,
                                        &text,
                                    );
                                    if saw_subagent && seq > subagent_max_seq {
                                        post_handoff_assistant_received = true;
                                        if pending_handoffs.values().any(|h| !h.finished) {
                                            self.poll_active_handoffs(
                                                &client,
                                                &mut pending_handoffs,
                                                &ctx.handle,
                                            )
                                            .await;
                                        }
                                    }
                                    if !pending_handoffs.values().any(|h| !h.finished) {
                                        let q = if saw_subagent && !post_handoff_assistant_received {
                                            self.config.subagent_settle_quiet
                                        } else {
                                            self.config.settle_quiet
                                        };
                                        quiet_deadline = Some(Instant::now() + q);
                                    }
                                }
                                PickleEvent::Chat(ChatEvent::Subagent {
                                    id,
                                    title,
                                    path,
                                    seq,
                                    ..
                                }) if is_primary_character_room => {
                                    last_thought_label = None;
                                    last_seq = last_seq.max(seq);
                                    saw_subagent = true;
                                    subagent_max_seq = subagent_max_seq.max(seq);
                                    post_handoff_assistant_received = false;
                                    let tc_id = format!("pickle-sub-{id}");
                                    seen_subagents.insert(id.clone());
                                    ctx.handle.send_tool_call(
                                        &tc_id,
                                        &title,
                                        "in_progress",
                                        Some(json!({ "path": path })),
                                    );
                                    let handoff_name = path
                                        .strip_prefix("handoffs/")
                                        .unwrap_or(&path)
                                        .to_owned();
                                    pending_handoffs.insert(
                                        id,
                                        ActiveHandoff {
                                            tc_id,
                                            title,
                                            name: handoff_name,
                                            last_status_text: None,
                                            last_plan: None,
                                            missing_polls: 0,
                                            finished: false,
                                        },
                                    );
                                    // Keep the turn open while the handoff runs instead of settling early.
                                    quiet_deadline = None;
                                    next_handoff_poll =
                                        Instant::now() + self.config.handoff_poll_interval;
                                }
                                PickleEvent::Chat(ChatEvent::AgentRequest {
                                    id,
                                    seq,
                                    state,
                                    request,
                                    ..
                                }) if is_primary_character_room => {
                                    if let Some(s) = seq {
                                        last_seq = last_seq.max(s);
                                    }
                                    let dead = state.as_deref().is_some_and(|s| {
                                        DEAD_CARD_STATES.contains(&s.to_ascii_lowercase().as_str())
                                    });
                                    if !dead
                                        && let Some(req) = request
                                        && handled_requests.insert(id.clone())
                                    {
                                        self.handle_agent_request(
                                            &client,
                                            &room_id,
                                            &id,
                                            &req,
                                            &ctx.handle,
                                        )
                                        .await;
                                        received_any_assistant = true;
                                        if !pending_handoffs.values().any(|h| !h.finished) {
                                            quiet_deadline =
                                                Some(Instant::now() + self.config.settle_quiet);
                                        }
                                    }
                                }
                                PickleEvent::Chat(ChatEvent::Responder { state })
                                    if is_primary_character_room && state == "chat_turn_finished" =>
                                {
                                    responder_finished = true;
                                    if saw_subagent
                                        && post_handoff_assistant_received
                                        && pending_handoffs.values().any(|h| !h.finished)
                                    {
                                        self.poll_active_handoffs(
                                            &client,
                                            &mut pending_handoffs,
                                            &ctx.handle,
                                        )
                                        .await;
                                    }
                                    let active = pending_handoffs.values().any(|h| !h.finished);
                                    if !active {
                                        if !received_any_assistant {
                                            let (new_seq, got_asst) = self
                                                .drain_history_delta_once(
                                                    &client,
                                                    &room_id,
                                                    delta_cursor,
                                                    &ctx.handle,
                                                    &mut emitted_by_msg,
                                                    &mut handled_requests,
                                                    &mut seen_subagents,
                                                    false,
                                                )
                                                .await;
                                            if new_seq > delta_cursor {
                                                delta_cursor = new_seq;
                                            }
                                            if new_seq > last_seq {
                                                last_seq = new_seq;
                                            }
                                            if got_asst {
                                                received_any_assistant = true;
                                            }
                                        }
                                        if received_any_assistant
                                            && (!saw_subagent || post_handoff_assistant_received)
                                        {
                                            break;
                                        }
                                        if received_any_assistant {
                                            quiet_deadline = Some(
                                                Instant::now() + self.config.subagent_settle_quiet,
                                            );
                                        }
                                    }
                                }
                                PickleEvent::Room(room_ev) => {
                                    let RoomEvent::Advanced {
                                        room_id: ev_room_id,
                                        last_seq: ev_seq,
                                        ..
                                    } = *room_ev;
                                    if ev_room_id == room_id && ev_seq > delta_cursor {
                                        let (new_seq, got_asst) = self
                                            .drain_history_delta_once(
                                                &client,
                                                &room_id,
                                                delta_cursor,
                                                &ctx.handle,
                                                &mut emitted_by_msg,
                                                &mut handled_requests,
                                                &mut seen_subagents,
                                                false,
                                            )
                                            .await;
                                        delta_cursor = delta_cursor.max(new_seq);
                                        last_seq = last_seq.max(new_seq);
                                        if got_asst {
                                            received_any_assistant = true;
                                            if saw_subagent && last_seq > subagent_max_seq {
                                                post_handoff_assistant_received = true;
                                            }
                                            if !pending_handoffs.values().any(|h| !h.finished) {
                                                quiet_deadline =
                                                    Some(Instant::now() + self.config.settle_quiet);
                                            }
                                        }
                                    }
                                }
                                PickleEvent::Unknown { name, .. }
                                    if is_primary_character_room && name == "chat" =>
                                {
                                    // Unrecognized chat SSE event (e.g. a server-updated agent_request
                                    // payload): drain history/delta from delta_cursor so interactive
                                    // request cards (otp/login/browser/choice) are never dropped.
                                    let (new_seq, got_asst) = self
                                        .drain_history_delta_once(
                                            &client,
                                            &room_id,
                                            delta_cursor,
                                            &ctx.handle,
                                            &mut emitted_by_msg,
                                            &mut handled_requests,
                                            &mut seen_subagents,
                                            false,
                                        )
                                        .await;
                                    delta_cursor = delta_cursor.max(new_seq);
                                    last_seq = last_seq.max(new_seq);
                                    if got_asst {
                                        received_any_assistant = true;
                                        if !pending_handoffs.values().any(|h| !h.finished) {
                                            quiet_deadline =
                                                Some(Instant::now() + self.config.settle_quiet);
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }

                // Finalize any remaining activity / handoff tool calls on turn exit.
                for tc_id in activity_tool_calls.drain() {
                    ctx.handle.update_tool_call(&tc_id, "completed", None);
                }
                let final_handoff_status = if *ctx.cancel.borrow() {
                    "failed"
                } else {
                    "completed"
                };
                for h in pending_handoffs.values_mut() {
                    if !h.finished {
                        ctx.handle.update_tool_call(
                            &h.tc_id,
                            final_handoff_status,
                            h.last_status_text.as_deref(),
                        );
                        h.finished = true;
                    }
                }

                // Always perform one idempotent delta drain from `delta_cursor` before finishing
                // the turn so any `agent_request` (e.g. otp/login/browser cards) or messages stored
                // at seqs before an SSE `Assistant` frame are never skipped.
                if !*ctx.cancel.borrow() && last_seq > delta_cursor {
                    let (new_seq, got_asst) = self
                        .drain_history_delta_once(
                            &client,
                            &room_id,
                            delta_cursor,
                            &ctx.handle,
                            &mut emitted_by_msg,
                            &mut handled_requests,
                            &mut seen_subagents,
                            false,
                        )
                        .await;
                    delta_cursor = delta_cursor.max(new_seq);
                    last_seq = last_seq.max(new_seq);
                    if got_asst {
                        received_any_assistant = true;
                    }
                }

                // If SSE closed early before any reply or open request arrived, fall back to history/delta.
                if !received_any_assistant && !responder_finished && !*ctx.cancel.borrow() {
                    last_seq = self
                        .poll_history_delta(
                            &client,
                            &room_id,
                            delta_cursor,
                            &mut ctx,
                            &mut emitted_by_msg,
                            &mut handled_requests,
                            &mut seen_subagents,
                            &mut received_any_assistant,
                            base_deadline.min(Instant::now() + Duration::from_secs(45)),
                        )
                        .await;
                }
            } else {
                last_seq = self
                    .poll_history_delta(
                        &client,
                        &room_id,
                        last_seq,
                        &mut ctx,
                        &mut emitted_by_msg,
                        &mut handled_requests,
                        &mut seen_subagents,
                        &mut received_any_assistant,
                        base_deadline.min(Instant::now() + Duration::from_secs(45)),
                    )
                    .await;
            }

            {
                let mut st = self.state.lock().await;
                let entry = st
                    .session_last_seq
                    .entry((session_id, room_id.clone()))
                    .or_insert(last_seq);
                if last_seq > *entry {
                    *entry = last_seq;
                }
            }
            if last_seq > turn_start_seq {
                let _ = client.mark_read(&room_id, last_seq).await;
            }

            if *ctx.cancel.borrow() {
                Ok(StopReason::Cancelled)
            } else {
                Ok(StopReason::EndTurn)
            }
        })
    }
}

fn emit_delta(
    handle: &SessionHandle,
    emitted: &mut HashMap<String, String>,
    received: &mut bool,
    msg_id: &str,
    raw: &str,
) {
    let formatted = converter::render_pickle_message(raw, None);
    if formatted.is_empty() {
        return;
    }
    let prev = emitted.get(msg_id).cloned().unwrap_or_default();
    if formatted == prev {
        return;
    }
    if let Some(delta) = formatted.strip_prefix(&prev) {
        if !delta.is_empty() {
            handle.send_text(delta, Some(msg_id));
        }
    } else if prev.is_empty() {
        handle.send_text(&formatted, Some(msg_id));
    } else {
        handle.send_text(&format!("\n\n{formatted}"), Some(msg_id));
    }
    emitted.insert(msg_id.to_owned(), formatted);
    *received = true;
}

fn is_handoff_terminal(state: &str) -> bool {
    TERMINAL_HANDOFF_STATES.contains(&state.trim().to_ascii_lowercase().as_str())
}

fn is_handoff_failed(state: &str) -> bool {
    FAILED_HANDOFF_STATES.contains(&state.trim().to_ascii_lowercase().as_str())
}

fn format_handoff_status(
    state: &str,
    phone_status: Option<&str>,
    latest_log: Option<&str>,
    result_text: Option<&str>,
    subtitle: Option<&str>,
) -> String {
    let mut parts = Vec::new();
    let st = state.trim();
    if !st.is_empty() {
        parts.push(format!("[{st}]"));
    }
    for piece in [phone_status, latest_log, result_text, subtitle]
        .into_iter()
        .flatten()
    {
        let p = clean_pickle_text(piece);
        if !p.is_empty() && !parts.iter().any(|existing| existing == &p) {
            parts.push(p);
        }
    }
    parts.join(" ")
}

impl PickleAcpDriver {
    async fn poll_active_handoffs(
        &self,
        client: &PickleClient,
        pending: &mut HashMap<String, ActiveHandoff>,
        handle: &SessionHandle,
    ) -> bool {
        let mut any_newly_finished = false;
        let handoffs_screen = client.get_handoffs().await.ok();

        for h in pending.values_mut().filter(|h| !h.finished) {
            let list_item: Option<&HandoffItem> = handoffs_screen.as_ref().and_then(|s| {
                s.active_items
                    .iter()
                    .chain(s.recent_items.iter())
                    .chain(s.items.iter())
                    .find(|it| it.name == h.name || it.title == h.title)
            });

            let detail = client.get_handoff(&h.name).await.ok();
            let resolved_state = detail
                .as_ref()
                .map(|d| d.state.as_str())
                .or_else(|| list_item.map(|it| it.state.as_str()));

            let Some(state) = resolved_state else {
                h.missing_polls = h.missing_polls.saturating_add(1);
                if h.missing_polls >= 3 {
                    h.finished = true;
                    any_newly_finished = true;
                    handle.update_tool_call(&h.tc_id, "completed", h.last_status_text.as_deref());
                }
                continue;
            };

            h.missing_polls = 0;

            if let Some(screen) = detail.as_ref() {
                let plan = converter::handoff_to_plan_entries(screen);
                if !plan.is_empty() && h.last_plan.as_ref() != Some(&plan) {
                    handle.send_plan(&plan);
                    h.last_plan = Some(plan);
                }
            }

            let phone_transcript = match list_item.and_then(|it| it.phone_call_id.as_deref()) {
                Some(call_id) if !call_id.is_empty() => client
                    .get_phone_call(call_id)
                    .await
                    .ok()
                    .map(|call| converter::format_phone_call_transcript(&call)),
                _ => None,
            };

            let status_text = phone_transcript.unwrap_or_else(|| {
                format_handoff_status(
                    state,
                    list_item.and_then(|it| it.phone_status_text.as_deref()),
                    detail
                        .as_ref()
                        .and_then(|d| d.latest_log_text.as_deref())
                        .or_else(|| list_item.and_then(|it| it.latest_log_text.as_deref())),
                    list_item.and_then(|it| it.result_text.as_deref()),
                    list_item.and_then(|it| it.subtitle.as_deref()),
                )
            });

            if is_handoff_terminal(state) {
                h.finished = true;
                any_newly_finished = true;
                let tool_status = if is_handoff_failed(state) {
                    "failed"
                } else {
                    "completed"
                };
                let out = (!status_text.is_empty()).then_some(status_text.as_str());
                handle.update_tool_call_rich(&h.tc_id, tool_status, None, out, None);
                if !status_text.is_empty() {
                    h.last_status_text = Some(status_text);
                }
            } else if !status_text.is_empty()
                && h.last_status_text.as_deref() != Some(status_text.as_str())
            {
                handle.update_tool_call_rich(
                    &h.tc_id,
                    "in_progress",
                    None,
                    Some(&status_text),
                    None,
                );
                h.last_status_text = Some(status_text);
            }
        }

        any_newly_finished
    }

    #[allow(clippy::too_many_arguments)]
    async fn drain_history_delta_once(
        &self,
        client: &PickleClient,
        room_id: &str,
        mut cursor: i64,
        handle: &SessionHandle,
        emitted_by_msg: &mut HashMap<String, String>,
        handled_requests: &mut HashSet<String>,
        seen_subagents: &mut HashSet<String>,
        emit_subagents_completed: bool,
    ) -> (i64, bool) {
        let mut emitted_any_assistant = false;
        for _ in 0..5 {
            let Ok(delta) = client.get_history_delta(room_id, cursor, Some(100)).await else {
                break;
            };
            for item in &delta.items {
                if item.seq > cursor {
                    cursor = item.seq;
                }
                if item.role == "assistant" {
                    let already_seen = emitted_by_msg.contains_key(&item.id);
                    if let Some(raw) = item.text.as_deref() {
                        let rendered =
                            converter::render_pickle_message(raw, item.app_references.as_ref());
                        let formatted = if !already_seen {
                            match item
                                .reply_to
                                .as_ref()
                                .and_then(converter::format_reply_quote)
                            {
                                Some(quote) if !rendered.is_empty() => {
                                    format!("{quote}\n\n{rendered}")
                                }
                                Some(quote) => quote,
                                None => rendered,
                            }
                        } else {
                            rendered
                        };
                        emit_delta(
                            handle,
                            emitted_by_msg,
                            &mut emitted_any_assistant,
                            &item.id,
                            &formatted,
                        );
                    }
                    if !already_seen
                        && converter::emit_history_attachments(item, handle, Some(&item.id)) > 0
                    {
                        emitted_any_assistant = true;
                    }
                } else if item.role == "subagent"
                    && emit_subagents_completed
                    && seen_subagents.insert(item.id.clone())
                {
                    let title = item.title.as_deref().unwrap_or("Pickle Task");
                    let tc_id = format!("pickle-sub-{}", item.id);
                    handle.send_tool_call(
                        &tc_id,
                        title,
                        "completed",
                        item.path.as_deref().map(|p| json!({ "path": p })),
                    );
                } else if item.role == "agent_request"
                    && !is_card_dead(item, &delta.card_states)
                    && let Some(req) = &item.request
                    && handled_requests.insert(item.id.clone())
                {
                    self.handle_agent_request(client, room_id, &item.id, req, handle)
                        .await;
                    emitted_any_assistant = true;
                }
            }
            if delta.next_after > cursor {
                cursor = delta.next_after;
            }
            if !delta.has_more {
                break;
            }
        }
        (cursor, emitted_any_assistant)
    }

    #[allow(clippy::too_many_arguments)]
    async fn poll_history_delta(
        &self,
        client: &PickleClient,
        room_id: &str,
        mut cursor: i64,
        ctx: &mut PromptContext,
        emitted_by_msg: &mut HashMap<String, String>,
        handled_requests: &mut HashSet<String>,
        seen_subagents: &mut HashSet<String>,
        received_any_assistant: &mut bool,
        deadline: Instant,
    ) -> i64 {
        while !*ctx.cancel.borrow() && Instant::now() < deadline {
            let (new_cursor, got_asst) = self
                .drain_history_delta_once(
                    client,
                    room_id,
                    cursor,
                    &ctx.handle,
                    emitted_by_msg,
                    handled_requests,
                    seen_subagents,
                    false,
                )
                .await;
            cursor = cursor.max(new_cursor);
            if got_asst {
                *received_any_assistant = true;
                break;
            }
            tokio::select! {
                _ = ctx.cancel.changed() => {
                    if *ctx.cancel.borrow() {
                        break;
                    }
                }
                _ = tokio::time::sleep(self.config.poll_interval) => {}
            }
        }
        cursor
    }
}
