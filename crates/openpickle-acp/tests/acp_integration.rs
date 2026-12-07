use std::sync::{Arc, Mutex};
use std::time::Duration;

use openpickle_acp::acp::{error_codes, serve_io};
use openpickle_acp::driver::{DriverConfig, PickleAcpDriver};
use openpickle_acp::store::{AcpSession, SessionStore};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

struct MockReply {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
}

impl MockReply {
    fn json(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            content_type: "application/json",
            body: body.into(),
        }
    }

    fn sse(body: impl Into<Vec<u8>>) -> Self {
        Self {
            status: 200,
            content_type: "text/event-stream",
            body: body.into(),
        }
    }
}

struct MockPickleServer {
    url: String,
    requests: Arc<Mutex<Vec<(String, String, String)>>>,
}

impl MockPickleServer {
    async fn start(
        handler: impl Fn(&str, &str, &str) -> MockReply + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reqs_clone = requests.clone();
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let handler = handler.clone();
                let reqs = reqs_clone.clone();
                tokio::spawn(handle_conn(stream, handler, reqs));
            }
        });
        Self {
            url: format!("http://{addr}"),
            requests,
        }
    }
}

type MockHandler = Arc<dyn Fn(&str, &str, &str) -> MockReply + Send + Sync>;

async fn handle_conn(
    mut stream: TcpStream,
    handler: MockHandler,
    requests: Arc<Mutex<Vec<(String, String, String)>>>,
) {
    let mut buf = vec![0u8; 65536];
    let Ok(n) = stream.read(&mut buf).await else {
        return;
    };
    if n == 0 {
        return;
    }
    let raw = String::from_utf8_lossy(&buf[..n]);
    let mut lines = raw.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_owned();
    let path = parts.next().unwrap_or("/").to_owned();
    let body = raw
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_owned())
        .unwrap_or_default();

    requests
        .lock()
        .unwrap()
        .push((method.clone(), path.clone(), body.clone()));
    let reply = handler(&method, &path, &body);
    let head = format!(
        "HTTP/1.1 {} OK\r\ncontent-type: {}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        reply.status,
        reply.content_type,
        reply.body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(&reply.body).await;
}

fn temp_store() -> SessionStore {
    let dir = std::env::temp_dir().join(format!("openpickle-acp-it-{}", uuid::Uuid::new_v4()));
    SessionStore::at(dir).unwrap()
}

fn fake_jwt(exp_offset_secs: i64) -> String {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let claims = json!({
        "sub": "user-live-1",
        "sid": "sid-1",
        "iat": now,
        "exp": now + exp_offset_secs,
        "sexp": now + 604_800,
    });
    format!(
        "eyJhbGciOiJFUzI1NiJ9.{}.sig",
        URL_SAFE_NO_PAD.encode(claims.to_string())
    )
}

fn sync_json() -> String {
    json!({
        "rev": 5,
        "rooms": [{
            "room_id": "room-char-1",
            "kind": "character",
            "title": "피클이",
            "peer": null,
            "member_count": 2,
            "last_seq": 10,
            "read_seq": 10,
            "role": "owner",
            "last_event_at": "2026-12-06T10:00:00Z",
            "observer": false,
            "unread": 0,
            "muted": false,
            "pinned_at": null,
            "peer_read_seq": null,
            "peer_read_at": null,
            "peer_joined_at": null,
            "request_id": "",
            "request_role": "",
            "extra_conversation_unread": false
        }]
    })
    .to_string()
}

fn test_config(store: SessionStore, base_url: String) -> DriverConfig {
    DriverConfig {
        store,
        base_url_override: Some(base_url),
        turn_timeout: Duration::from_secs(10),
        handoff_timeout: Duration::from_secs(15),
        settle_quiet: Duration::from_millis(120),
        subagent_settle_quiet: Duration::from_millis(300),
        poll_interval: Duration::from_millis(40),
        handoff_poll_interval: Duration::from_millis(50),
    }
}

#[tokio::test]
async fn unauthenticated_session_new_returns_t3_code_auth_required() {
    let store = temp_store();
    let driver = Arc::new(PickleAcpDriver::new(test_config(
        store.clone(),
        "http://127.0.0.1:1".into(),
    )));

    let (client_in, server_in) = tokio::io::duplex(65536);
    let (server_out, client_out) = tokio::io::duplex(65536);
    let server = tokio::spawn(serve_io(driver, BufReader::new(server_in), server_out));

    let mut writer = client_in;
    let mut reader = BufReader::new(client_out).lines();

    writer
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1}}\n")
        .await
        .unwrap();
    let init: Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(init["result"]["protocolVersion"], 1);
    assert_eq!(init["result"]["agentInfo"]["name"], "openpickle-acp");
    assert_eq!(init["result"]["agentCapabilities"]["loadSession"], true);
    assert!(init["result"]["authMethods"].as_array().unwrap().len() >= 2);

    writer
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/new\",\"params\":{\"cwd\":\"/tmp\"}}\n")
        .await
        .unwrap();
    let err: Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(err["error"]["code"], error_codes::AUTH_REQUIRED);

    drop(writer);
    let _ = server.await;
    let _ = std::fs::remove_dir_all(store.root());
}

#[tokio::test]
async fn streams_sse_replies_and_answers_agent_request_cards_via_permission_prompt() {
    let sse_payload = concat!(
        "event: chat\n",
        "data: {\"v\":1,\"kind\":\"activity\",\"state\":\"thinking\",\"label\":\"검색 중\"}\n\n",
        "event: chat\n",
        "data: {\"v\":1,\"kind\":\"assistant_partial\",\"role\":\"assistant\",\"id\":\"m-1\",\"text\":\"<bubble>안녕&amp;\",\"at\":1.0,\"channel\":\"chat\",\"parts\":[0]}\n\n",
        "event: chat\n",
        "data: {\"v\":1,\"kind\":\"assistant\",\"role\":\"assistant\",\"id\":\"m-1\",\"text\":\"<bubble>안녕&amp; 반가워<br/>테스트\\uF8FF</bubble>\",\"at\":1.0,\"seq\":11,\"channel\":\"chat\",\"parts\":[0],\"prev_seq\":10}\n\n",
        "event: chat\n",
        "data: {\"v\":1,\"kind\":\"agent_request\",\"id\":\"req-99\",\"seq\":12,\"at\":2.0,\"state\":\"pending\",\"request\":{\"kind\":\"choice\",\"question\":\"어디로 예약할까요?\",\"recommended\":1,\"options\":[{\"id\":\"opt_a\",\"label\":\"강남점\"},{\"id\":\"opt_b\",\"label\":\"성수점\"}]}}\n\n",
        "event: chat\n",
        "data: {\"v\":1,\"kind\":\"responder\",\"state\":\"chat_turn_finished\"}\n\n",
    );

    let server = MockPickleServer::start(move |method, path, _| match (method, path) {
        ("GET", "/api/sync") => MockReply::json(200, sync_json()),
        ("GET", "/api/events") => MockReply::sse(sse_payload),
        ("POST", "/api/rooms/room-char-1/messages") => {
            MockReply::json(200, r#"{"status":"ok","responder":"chat","seq":null}"#)
        }
        ("POST", "/api/chat/requests/req-99/answer") => MockReply::json(200, r#"{"status":"ok"}"#),
        _ => MockReply::json(404, r#"{"detail":"not_found"}"#),
    })
    .await;

    let store = temp_store();
    store
        .save(&AcpSession {
            login_session_token: "ls_test".into(),
            access_token: Some(fake_jwt(300)),
            expires_at: Some("2030-01-01T00:00:00Z".into()),
            user_id: Some("user-live-1".into()),
            device_id: "DEV-1".into(),
            base_url: Some(server.url.clone()),
        })
        .unwrap();

    let driver = Arc::new(PickleAcpDriver::new(test_config(
        store.clone(),
        server.url.clone(),
    )));

    let (mut writer, server_in) = tokio::io::duplex(65536);
    let (server_out, client_out) = tokio::io::duplex(65536);
    let srv = tokio::spawn(serve_io(driver, BufReader::new(server_in), server_out));
    let mut reader = BufReader::new(client_out).lines();

    // session/new
    writer
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/new\",\"params\":{\"cwd\":\"/tmp\"}}\n")
        .await
        .unwrap();
    let session_id = loop {
        let msg: Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        if msg.get("id") == Some(&json!(1)) {
            break msg["result"]["sessionId"].as_str().unwrap().to_owned();
        }
    };

    // session/prompt
    let prompt = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": "저녁 예약해줘" }]
        }
    });
    writer
        .write_all(format!("{prompt}\n").as_bytes())
        .await
        .unwrap();

    let mut full_text = String::new();
    let mut saw_thought = false;
    let mut answered_permission = false;

    loop {
        let line = reader.next_line().await.unwrap().unwrap();
        let msg: Value = serde_json::from_str(&line).unwrap();

        if msg.get("method").and_then(Value::as_str) == Some("session/request_permission") {
            let req_id = msg["id"].clone();
            // Recommended option (`opt_b` = 성수점) must be placed first!
            let opts = msg["params"]["options"].as_array().unwrap();
            assert_eq!(opts[0]["optionId"], "opt_b");
            assert!(opts[0]["name"].as_str().unwrap().contains("Recommended"));
            let reply = json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": { "outcome": { "outcome": "selected", "optionId": "opt_b" } }
            });
            writer
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
            answered_permission = true;
            continue;
        }

        if msg.get("method").and_then(Value::as_str) == Some("session/update") {
            let upd = &msg["params"]["update"];
            match upd["sessionUpdate"].as_str() {
                Some("agent_thought_chunk") => saw_thought = true,
                Some("agent_message_chunk") => {
                    if let Some(t) = upd["content"]["text"].as_str() {
                        full_text.push_str(t);
                    }
                }
                _ => {}
            }
            continue;
        }

        if msg.get("id") == Some(&json!(2)) {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }

    assert!(saw_thought);
    assert!(answered_permission);
    assert_eq!(full_text, "안녕& 반가워\n테스트");

    // Verify POST /api/chat/requests/req-99/answer was called with option_id = opt_b.
    let reqs = server.requests.lock().unwrap().clone();
    let answer_call = reqs
        .iter()
        .find(|(m, p, _)| m == "POST" && p == "/api/chat/requests/req-99/answer")
        .expect("expected POST /api/chat/requests/req-99/answer");
    let answer_body: Value = serde_json::from_str(&answer_call.2).unwrap();
    assert_eq!(answer_body["option_id"], "opt_b");

    drop(writer);
    let _ = srv.await;
    let _ = std::fs::remove_dir_all(store.root());
}

#[tokio::test]
async fn suspended_account_surfaces_clear_error_without_retrying() {
    let server = MockPickleServer::start(|_, path, _| {
        if path == "/api/sync" {
            MockReply::json(403, r#"{"detail":"account_suspended"}"#)
        } else {
            MockReply::json(404, r#"{"detail":"not_found"}"#)
        }
    })
    .await;

    let store = temp_store();
    store
        .save(&AcpSession {
            login_session_token: "ls_test".into(),
            access_token: Some(fake_jwt(300)),
            expires_at: None,
            user_id: None,
            device_id: "DEV-1".into(),
            base_url: Some(server.url.clone()),
        })
        .unwrap();

    let driver = Arc::new(PickleAcpDriver::new(test_config(
        store.clone(),
        server.url.clone(),
    )));

    let (mut writer, server_in) = tokio::io::duplex(65536);
    let (server_out, client_out) = tokio::io::duplex(65536);
    let srv = tokio::spawn(serve_io(driver, BufReader::new(server_in), server_out));
    let mut reader = BufReader::new(client_out).lines();

    writer
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/new\",\"params\":{\"cwd\":\"/tmp\"}}\n")
        .await
        .unwrap();
    let resp: Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(resp["error"]["code"], error_codes::INTERNAL_ERROR);
    assert!(
        resp["error"]["message"]
            .as_str()
            .unwrap()
            .contains("suspended")
    );
    assert_eq!(server.requests.lock().unwrap().len(), 1);

    drop(writer);
    let _ = srv.await;
    let _ = std::fs::remove_dir_all(store.root());
}

#[tokio::test]
async fn unwraps_t3_prompt_envelope_and_supports_turn1_slash_commands() {
    let sse_payload = concat!(
        "event: chat\n",
        "data: {\"v\":1,\"kind\":\"assistant\",\"role\":\"assistant\",\"id\":\"m-hi\",\"text\":\"<bubble>반가워요!</bubble>\",\"at\":1.0,\"seq\":11,\"channel\":\"chat\",\"parts\":[0],\"prev_seq\":10}\n\n",
        "event: chat\n",
        "data: {\"v\":1,\"kind\":\"responder\",\"state\":\"chat_turn_finished\"}\n\n",
    );

    let server = MockPickleServer::start(move |method, path, _| match (method, path) {
        ("GET", "/api/sync") => MockReply::json(200, sync_json()),
        ("GET", "/api/events") => MockReply::sse(sse_payload),
        ("POST", "/api/rooms/room-char-1/messages") => {
            MockReply::json(200, r#"{"status":"ok","responder":"chat","seq":null}"#)
        }
        ("PUT", "/api/rooms/room-char-1/read") => MockReply::json(200, r#"{"status":"ok"}"#),
        _ => MockReply::json(404, r#"{"detail":"not_found"}"#),
    })
    .await;

    let store = temp_store();
    store
        .save(&AcpSession {
            login_session_token: "ls_test".into(),
            access_token: Some(fake_jwt(300)),
            expires_at: None,
            user_id: Some("user-live-1".into()),
            device_id: "DEV-1".into(),
            base_url: Some(server.url.clone()),
        })
        .unwrap();

    let driver = Arc::new(PickleAcpDriver::new(test_config(
        store.clone(),
        server.url.clone(),
    )));
    let (mut writer, server_in) = tokio::io::duplex(65536);
    let (server_out, client_out) = tokio::io::duplex(65536);
    let srv = tokio::spawn(serve_io(driver, BufReader::new(server_in), server_out));
    let mut reader = BufReader::new(client_out).lines();

    writer
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/new\",\"params\":{\"cwd\":\"/tmp\"}}\n")
        .await
        .unwrap();
    let session_id = loop {
        let msg: Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        if msg.get("id") == Some(&json!(1)) {
            break msg["result"]["sessionId"].as_str().unwrap().to_owned();
        }
    };

    // Turn 1 slash command wrapped in T3 Code envelope must NOT be sent as a chat message.
    let wrapped_slash = "<t3_code_instructions>rules</t3_code_instructions>\n\n<user_request>\n/rooms\n</user_request>\n<runtime_info>info</runtime_info>";
    let prompt_slash = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": wrapped_slash }]
        }
    });
    writer
        .write_all(format!("{prompt_slash}\n").as_bytes())
        .await
        .unwrap();
    let mut slash_text = String::new();
    loop {
        let msg: Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        if msg.get("method").and_then(Value::as_str) == Some("session/update")
            && msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        {
            slash_text.push_str(
                msg["params"]["update"]["content"]["text"]
                    .as_str()
                    .unwrap_or(""),
            );
        }
        if msg.get("id") == Some(&json!(2)) {
            break;
        }
    }
    assert!(slash_text.contains("room-char-1"));

    // Wrapped normal user message must strip T3 harness instructions before POST /messages.
    let wrapped_hi = "<t3_code_instructions>8KB harness prompt</t3_code_instructions>\n\n<user_request>\n안녕?\n</user_request>\n<runtime_info>info</runtime_info>\n<pull_request_linking>pr</pull_request_linking>";
    let prompt_hi = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": wrapped_hi }]
        }
    });
    writer
        .write_all(format!("{prompt_hi}\n").as_bytes())
        .await
        .unwrap();
    loop {
        let msg: Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        if msg.get("id") == Some(&json!(3)) {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }

    let reqs = server.requests.lock().unwrap().clone();
    let sent_msgs: Vec<_> = reqs
        .iter()
        .filter(|(m, p, _)| m == "POST" && p == "/api/rooms/room-char-1/messages")
        .collect();
    assert_eq!(sent_msgs.len(), 1);
    let sent_body: Value = serde_json::from_str(&sent_msgs[0].2).unwrap();
    assert_eq!(sent_body["text"], "안녕?");

    drop(writer);
    let _ = srv.await;
    let _ = std::fs::remove_dir_all(store.root());
}

#[tokio::test]
async fn waits_for_active_phone_handoff_and_delivers_post_call_summary() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let sse_payload = concat!(
        "event: chat\n",
        "data: {\"v\":1,\"kind\":\"assistant\",\"role\":\"assistant\",\"id\":\"m-start\",\"text\":\"<bubble>네! 지금 바로 테스트 전화 걸어볼게요.</bubble>\",\"at\":1.0,\"seq\":11,\"channel\":\"chat\",\"parts\":[0],\"prev_seq\":10}\n\n",
        "event: chat\n",
        "data: {\"v\":1,\"kind\":\"subagent\",\"role\":\"subagent\",\"id\":\"call-1\",\"title\":\"📞 테스트 전화 걸기\",\"path\":\"handoffs/test-call\",\"at\":1.5,\"seq\":12,\"prev_seq\":11,\"channel\":\"chat\"}\n\n",
        "event: chat\n",
        "data: {\"v\":1,\"kind\":\"responder\",\"state\":\"chat_turn_finished\"}\n\n",
    );

    let handoff_polls = Arc::new(AtomicUsize::new(0));
    let handoff_polls_clone = handoff_polls.clone();
    let sse_calls = Arc::new(AtomicUsize::new(0));
    let sse_calls_clone = sse_calls.clone();

    let server = MockPickleServer::start(move |method, path, _| match (method, path) {
        ("GET", "/api/sync") => MockReply::json(200, sync_json()),
        ("GET", "/api/events") => {
            let n = sse_calls_clone.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                MockReply::sse(sse_payload)
            } else {
                MockReply::sse("")
            }
        }
        ("POST", "/api/rooms/room-char-1/messages") => {
            MockReply::json(200, r#"{"status":"ok","responder":"chat","seq":null}"#)
        }
        ("GET", "/api/screens/handoffs") => {
            let n = handoff_polls_clone.load(Ordering::SeqCst);
            let state = if n < 1 { "running" } else { "done" };
            MockReply::json(
                200,
                json!({
                    "kind": "handoffs",
                    "items": [{
                        "name": "test-call",
                        "title": "📞 테스트 전화 걸기",
                        "state": state,
                        "subtitle": if n < 1 { Value::Null } else { json!("통화 완료") },
                        "requested_at_epoch_ms": 1000.0,
                        "time_text": "now",
                        "phone_status_text": if n < 1 { json!("통화 연결 중") } else { Value::Null }
                    }],
                    "handoff_estimate_pct": if n < 1 { 50.0 } else { 100.0 },
                    "active_items": [],
                    "recent_items": [],
                    "active_count": if n < 1 { 1 } else { 0 },
                    "recent_count": 1,
                    "sections": []
                })
                .to_string(),
            )
        }
        ("GET", p) if p.starts_with("/api/screens/handoff?") => {
            let n = handoff_polls_clone.fetch_add(1, Ordering::SeqCst);
            let state = if n == 0 { "running" } else { "done" };
            MockReply::json(
                200,
                json!({
                    "kind": "handoff",
                    "state": state,
                    "title": "📞 테스트 전화 걸기",
                    "requested_at_epoch_ms": 1000.0,
                    "latest_log_text": if n == 0 { "전화를 거는 중입니다" } else { "통화가 종료되었습니다" }
                })
                .to_string(),
            )
        }
        ("GET", p) if p.starts_with("/api/rooms/room-char-1/history/delta") => {
            if handoff_polls_clone.load(Ordering::SeqCst) >= 2 {
                MockReply::json(
                    200,
                    json!({
                        "v": 1,
                        "items": [{
                            "role": "assistant",
                            "id": "m-call-summary",
                            "text": "<bubble>통화 잘 연결돼서 다행이에요! 말씀하신 내용 정리했습니다.</bubble>",
                            "at": 5.0,
                            "seq": 13
                        }],
                        "reactions": [],
                        "card_states": [],
                        "next_after": 13,
                        "has_more": false,
                        "head_seq": 13,
                        "log_epoch": "e1",
                        "projection_version": 1,
                        "read_seq": 10
                    })
                    .to_string(),
                )
            } else {
                MockReply::json(
                    200,
                    json!({
                        "v": 1,
                        "items": [],
                        "reactions": [],
                        "card_states": [],
                        "next_after": 12,
                        "has_more": false,
                        "head_seq": 12,
                        "log_epoch": "e1",
                        "projection_version": 1,
                        "read_seq": 10
                    })
                    .to_string(),
                )
            }
        }
        ("PUT", "/api/rooms/room-char-1/read") => MockReply::json(200, r#"{"status":"ok"}"#),
        _ => MockReply::json(404, r#"{"detail":"not_found"}"#),
    })
    .await;

    let store = temp_store();
    store
        .save(&AcpSession {
            login_session_token: "ls_test".into(),
            access_token: Some(fake_jwt(300)),
            expires_at: None,
            user_id: Some("user-live-1".into()),
            device_id: "DEV-1".into(),
            base_url: Some(server.url.clone()),
        })
        .unwrap();

    let driver = Arc::new(PickleAcpDriver::new(test_config(
        store.clone(),
        server.url.clone(),
    )));
    let (mut writer, server_in) = tokio::io::duplex(65536);
    let (server_out, client_out) = tokio::io::duplex(65536);
    let srv = tokio::spawn(serve_io(driver, BufReader::new(server_in), server_out));
    let mut reader = BufReader::new(client_out).lines();

    writer
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/new\",\"params\":{\"cwd\":\"/tmp\"}}\n")
        .await
        .unwrap();
    let session_id = loop {
        let msg: Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        if msg.get("id") == Some(&json!(1)) {
            break msg["result"]["sessionId"].as_str().unwrap().to_owned();
        }
    };

    let prompt = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": "나한테 테스트 전화 한번 걸어봐줄 수있어?" }]
        }
    });
    writer
        .write_all(format!("{prompt}\n").as_bytes())
        .await
        .unwrap();

    let mut chunks = Vec::new();
    let mut tool_updates = Vec::new();
    loop {
        let msg: Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        if msg.get("method").and_then(Value::as_str) == Some("session/update") {
            let upd = &msg["params"]["update"];
            match upd["sessionUpdate"].as_str() {
                Some("agent_message_chunk") => {
                    chunks.push(upd["content"]["text"].as_str().unwrap_or("").to_owned());
                }
                Some("tool_call_update") => {
                    tool_updates.push((
                        upd["toolCallId"].as_str().unwrap_or("").to_owned(),
                        upd["status"].as_str().unwrap_or("").to_owned(),
                    ));
                }
                _ => {}
            }
        }
        if msg.get("id") == Some(&json!(2)) {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }

    let combined = chunks.join("\n");
    assert!(combined.contains("지금 바로 테스트 전화 걸어볼게요"));
    assert!(
        combined.contains("통화 잘 연결돼서 다행이에요"),
        "expected post-call summary in same turn, got: {combined}"
    );
    assert!(
        tool_updates
            .iter()
            .any(|(id, st)| id == "pickle-sub-call-1" && st == "in_progress"),
        "expected live in_progress update for phone handoff: {tool_updates:?}"
    );
    assert!(
        tool_updates
            .iter()
            .any(|(id, st)| id == "pickle-sub-call-1" && st == "completed"),
        "expected completed update for phone handoff: {tool_updates:?}"
    );

    let reqs = server.requests.lock().unwrap().clone();
    let mark_read = reqs
        .iter()
        .find(|(m, p, _)| m == "PUT" && p == "/api/rooms/room-char-1/read")
        .expect("expected PUT /read");
    let read_body: Value = serde_json::from_str(&mark_read.2).unwrap();
    assert_eq!(read_body["seq"], 13);

    drop(writer);
    let _ = srv.await;
    let _ = std::fs::remove_dir_all(store.root());
}

#[tokio::test]
async fn catches_up_missed_idle_messages_and_deduplicates_thinking_and_supports_pair_rooms() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let sync_calls = Arc::new(AtomicUsize::new(0));
    let sync_calls_clone = sync_calls.clone();

    let server = MockPickleServer::start(move |method, path, _| match (method, path) {
        ("GET", "/api/sync") => {
            let n = sync_calls_clone.fetch_add(1, Ordering::SeqCst);
            let char_seq = if n == 0 { 10 } else { 12 };
            MockReply::json(
                200,
                json!({
                    "rev": 5 + n,
                    "rooms": [
                        {
                            "room_id": "room-char-1",
                            "kind": "character",
                            "title": "",
                            "peer": null,
                            "member_count": 2,
                            "last_seq": char_seq,
                            "read_seq": 10,
                            "role": "owner",
                            "last_event_at": "2026-12-07T08:00:00Z",
                            "observer": false,
                            "unread": 0,
                            "muted": false,
                            "pinned_at": null,
                            "peer_read_seq": null,
                            "peer_read_at": null,
                            "peer_joined_at": null,
                            "request_id": "",
                            "request_role": "",
                            "extra_conversation_unread": false
                        },
                        {
                            "room_id": "room-pair-abcdef12",
                            "kind": "character_pair",
                            "title": "",
                            "peer": {
                                "user_id": "u2",
                                "handle": "alice",
                                "display_name": "Alice",
                                "avatar_url": "",
                                "character_avatar_url": "",
                                "character_name": ""
                            },
                            "member_count": 2,
                            "last_seq": 20,
                            "read_seq": 20,
                            "role": "member",
                            "last_event_at": "2026-12-07T08:00:00Z",
                            "observer": false,
                            "unread": 0,
                            "muted": false,
                            "pinned_at": null,
                            "peer_read_seq": null,
                            "peer_read_at": null,
                            "peer_joined_at": null,
                            "request_id": "",
                            "request_role": "",
                            "extra_conversation_unread": false
                        }
                    ]
                })
                .to_string(),
            )
        }
        ("GET", p) if p.starts_with("/api/rooms/room-char-1/history/delta") => MockReply::json(
            200,
            json!({
                "v": 1,
                "items": [{
                    "role": "assistant",
                    "id": "m-idle-alert",
                    "text": "<bubble>원/달러 환율이 1,312.89원까지 내려갔어요.</bubble>",
                    "at": 2.0,
                    "seq": 12
                }],
                "reactions": [],
                "card_states": [],
                "next_after": 12,
                "has_more": false,
                "head_seq": 12,
                "log_epoch": "e1",
                "projection_version": 1,
                "read_seq": 10
            })
            .to_string(),
        ),
        ("GET", p) if p.starts_with("/api/rooms/room-pair-abcdef12/history/delta") => {
            MockReply::json(
                200,
                json!({
                    "v": 1,
                    "items": [{
                        "role": "assistant",
                        "id": "m-pair-reply",
                        "text": "<bubble>페어방 답장입니다!</bubble>",
                        "at": 3.0,
                        "seq": 21
                    }],
                    "reactions": [],
                    "card_states": [],
                    "next_after": 21,
                    "has_more": false,
                    "head_seq": 21,
                    "log_epoch": "e1",
                    "projection_version": 1,
                    "read_seq": 20
                })
                .to_string(),
            )
        }
        ("GET", "/api/events") => {
            let n = sync_calls_clone.load(Ordering::SeqCst);
            if n <= 2 {
                MockReply::sse(concat!(
                    "event: chat\n",
                    "data: {\"v\":1,\"kind\":\"activity\",\"state\":\"thinking\"}\n\n",
                    "event: chat\n",
                    "data: {\"v\":1,\"kind\":\"activity\",\"state\":\"thinking\"}\n\n",
                    "event: chat\n",
                    "data: {\"v\":1,\"kind\":\"activity\",\"state\":\"thinking\"}\n\n",
                    "event: chat\n",
                    "data: {\"v\":1,\"kind\":\"assistant\",\"role\":\"assistant\",\"id\":\"m-turn2\",\"text\":\"<bubble>업데이트 확인했어요!</bubble>\",\"at\":3.0,\"seq\":13,\"channel\":\"chat\",\"parts\":[0],\"prev_seq\":12}\n\n",
                    "event: chat\n",
                    "data: {\"v\":1,\"kind\":\"responder\",\"state\":\"chat_turn_finished\"}\n\n",
                ))
            } else {
                MockReply::sse(concat!(
                    "event: chat\n",
                    "data: {\"v\":1,\"kind\":\"assistant\",\"role\":\"assistant\",\"id\":\"m-wrong-room\",\"text\":\"<bubble>메인방 잡음</bubble>\",\"at\":4.0,\"seq\":99,\"channel\":\"chat\",\"parts\":[0],\"prev_seq\":13}\n\n",
                    "event: room\n",
                    "data: {\"v\":1,\"kind\":\"advanced\",\"room_id\":\"room-pair-abcdef12\",\"last_seq\":21,\"room\":{\"room_id\":\"room-pair-abcdef12\",\"kind\":\"character_pair\",\"title\":\"\",\"peer\":null,\"member_count\":2,\"last_seq\":21,\"read_seq\":20,\"role\":\"member\",\"last_event_at\":\"2026-12-07T08:01:00Z\",\"observer\":false,\"unread\":1,\"muted\":false,\"pinned_at\":null,\"peer_read_seq\":null,\"peer_read_at\":null,\"peer_joined_at\":null,\"request_id\":\"\",\"request_role\":\"\",\"extra_conversation_unread\":false}}\n\n",
                ))
            }
        }
        ("POST", p) if p.ends_with("/messages") => {
            MockReply::json(200, r#"{"status":"ok","responder":"chat","seq":null}"#)
        }
        ("PUT", p) if p.ends_with("/read") => MockReply::json(200, r#"{"status":"ok"}"#),
        _ => MockReply::json(404, r#"{"detail":"not_found"}"#),
    })
    .await;

    let store = temp_store();
    store
        .save(&AcpSession {
            login_session_token: "ls_test".into(),
            access_token: Some(fake_jwt(300)),
            expires_at: None,
            user_id: Some("user-live-1".into()),
            device_id: "DEV-1".into(),
            base_url: Some(server.url.clone()),
        })
        .unwrap();

    let driver = Arc::new(PickleAcpDriver::new(test_config(
        store.clone(),
        server.url.clone(),
    )));
    let (mut writer, server_in) = tokio::io::duplex(65536);
    let (server_out, client_out) = tokio::io::duplex(65536);
    let srv = tokio::spawn(serve_io(driver, BufReader::new(server_in), server_out));
    let mut reader = BufReader::new(client_out).lines();

    writer
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/new\",\"params\":{\"cwd\":\"/tmp\"}}\n")
        .await
        .unwrap();
    let (session_id, opts) = loop {
        let msg: Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        if msg.get("id") == Some(&json!(1)) {
            break (
                msg["result"]["sessionId"].as_str().unwrap().to_owned(),
                msg["result"]["configOptions"][0]["options"]
                    .as_array()
                    .unwrap()
                    .clone(),
            );
        }
    };
    assert_eq!(opts[0]["name"], "Pickle (Main)");
    assert_eq!(opts[1]["name"], "Alice");

    let prompt = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": "업데이트가??" }]
        }
    });
    writer
        .write_all(format!("{prompt}\n").as_bytes())
        .await
        .unwrap();

    let mut texts = Vec::new();
    let mut thoughts = Vec::new();
    loop {
        let msg: Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        if msg.get("method").and_then(Value::as_str) == Some("session/update") {
            let upd = &msg["params"]["update"];
            match upd["sessionUpdate"].as_str() {
                Some("agent_message_chunk") => {
                    texts.push(upd["content"]["text"].as_str().unwrap_or("").to_owned());
                }
                Some("agent_thought_chunk") => {
                    thoughts.push(upd["content"]["text"].as_str().unwrap_or("").to_owned());
                }
                _ => {}
            }
        }
        if msg.get("id") == Some(&json!(2)) {
            break;
        }
    }
    assert!(texts.iter().any(|t| t.contains("1,312.89원")));
    assert!(texts.iter().any(|t| t.contains("업데이트 확인했어요")));
    assert_eq!(
        thoughts.len(),
        1,
        "expected deduplicated thinking chunk: {thoughts:?}"
    );

    let switch = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "session/set_model",
        "params": { "sessionId": session_id, "modelId": "room-pair-abcdef12" }
    });
    writer
        .write_all(format!("{switch}\n").as_bytes())
        .await
        .unwrap();
    loop {
        let msg: Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        if msg.get("id") == Some(&json!(3)) {
            break;
        }
    }

    let pair_prompt = json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": "안녕 페어방" }]
        }
    });
    writer
        .write_all(format!("{pair_prompt}\n").as_bytes())
        .await
        .unwrap();

    let mut pair_texts = Vec::new();
    loop {
        let msg: Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        if msg.get("method").and_then(Value::as_str) == Some("session/update")
            && msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        {
            pair_texts.push(
                msg["params"]["update"]["content"]["text"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned(),
            );
        }
        if msg.get("id") == Some(&json!(4)) {
            break;
        }
    }
    assert!(pair_texts.iter().any(|t| t.contains("페어방 답장입니다")));
    assert!(
        !pair_texts.iter().any(|t| t.contains("메인방 잡음")),
        "primary character room ChatEvent leaked into pair room: {pair_texts:?}"
    );

    drop(writer);
    let _ = srv.await;
    let _ = std::fs::remove_dir_all(store.root());
}

#[tokio::test]
async fn excludes_observer_rooms_and_catches_missed_otp_agent_request_via_delta() {
    let server = MockPickleServer::start(move |method, path, _| match (method, path) {
        ("GET", "/api/sync") => MockReply::json(
            200,
            json!({
                "rev": 10,
                "rooms": [
                    {
                        "room_id": "room-char-1",
                        "kind": "character",
                        "title": "",
                        "peer": null,
                        "member_count": 2,
                        "last_seq": 100,
                        "read_seq": 100,
                        "role": "member",
                        "last_event_at": "2026-12-07T09:00:00Z",
                        "observer": false,
                        "unread": 0,
                        "muted": false,
                        "pinned_at": null,
                        "peer_read_seq": null,
                        "peer_read_at": null,
                        "peer_joined_at": null,
                        "request_id": "",
                        "request_role": "",
                        "extra_conversation_unread": false
                    },
                    {
                        "room_id": "room-observer-1",
                        "kind": "character_pair",
                        "title": "",
                        "peer": {
                            "user_id": "u-obs",
                            "handle": "jaemin",
                            "display_name": "김재민",
                            "avatar_url": "",
                            "character_avatar_url": "",
                            "character_name": ""
                        },
                        "member_count": 2,
                        "last_seq": 20,
                        "read_seq": 20,
                        "role": "member",
                        "last_event_at": "2026-12-07T09:00:00Z",
                        "observer": true,
                        "unread": 0,
                        "muted": false,
                        "pinned_at": null,
                        "peer_read_seq": null,
                        "peer_read_at": null,
                        "peer_joined_at": null,
                        "request_id": "",
                        "request_role": "",
                        "extra_conversation_unread": false
                    }
                ]
            })
            .to_string(),
        ),
        ("GET", "/api/events") => {
            let sse = concat!(
                "event: chat\n",
                "data: {\"v\":1,\"kind\":\"card_open\",\"id\":\"ask:ali:1\",\"seq\":104}\n\n",
                "event: chat\n",
                "data: {\"v\":1,\"kind\":\"assistant\",\"role\":\"assistant\",\"id\":\"m-106\",\"text\":\"<bubble>알리익스프레스 로그인 창부터 띄울게요.</bubble>\",\"at\":1.0,\"seq\":106,\"channel\":\"chat\",\"parts\":[0],\"prev_seq\":104}\n\n",
                "event: chat\n",
                "data: {\"v\":1,\"kind\":\"responder\",\"state\":\"chat_turn_finished\"}\n\n",
            );
            MockReply::sse(sse)
        }
        ("POST", "/api/rooms/room-char-1/messages") => {
            MockReply::json(200, r#"{"status":"ok","responder":"chat","seq":null}"#)
        }
        ("GET", p) if p.starts_with("/api/rooms/room-char-1/history/delta") => MockReply::json(
            200,
            json!({
                "v": 1,
                "items": [
                    {
                        "role": "agent_request",
                        "id": "ask:ali:1",
                        "at": 1.0,
                        "seq": 104,
                        "state": "pending",
                        "request": {
                            "kind": "otp",
                            "service": "AliExpress"
                        }
                    },
                    {
                        "role": "assistant",
                        "id": "m-106",
                        "text": "<bubble>알리익스프레스 로그인 창부터 띄울게요.</bubble>",
                        "at": 1.0,
                        "seq": 106
                    }
                ],
                "card_states": [],
                "reactions": [],
                "next_after": 106,
                "has_more": false,
                "head_seq": 106,
                "log_epoch": "e1",
                "projection_version": 1,
                "read_seq": 100
            })
            .to_string(),
        ),
        ("PUT", "/api/rooms/room-char-1/read") => MockReply::json(200, r#"{"status":"ok"}"#),
        _ => MockReply::json(404, r#"{"detail":"not_found"}"#),
    })
    .await;

    let store = temp_store();
    store
        .save(&AcpSession {
            login_session_token: "ls_test_token".into(),
            access_token: Some(fake_jwt(300)),
            expires_at: None,
            user_id: Some("u-1".into()),
            device_id: "DEV-TEST".into(),
            base_url: Some(server.url.clone()),
        })
        .unwrap();

    let driver = Arc::new(PickleAcpDriver::new(test_config(
        store.clone(),
        server.url.clone(),
    )));
    let (mut writer, server_in) = tokio::io::duplex(65536);
    let (server_out, client_out) = tokio::io::duplex(65536);
    let srv = tokio::spawn(serve_io(driver, BufReader::new(server_in), server_out));
    let mut reader = BufReader::new(client_out).lines();

    writer
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/new\",\"params\":{\"cwd\":\"/tmp\"}}\n")
        .await
        .unwrap();
    let (session_id, opts) = loop {
        let msg: Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        if msg.get("id") == Some(&json!(1)) {
            break (
                msg["result"]["sessionId"].as_str().unwrap().to_owned(),
                msg["result"]["configOptions"][0]["options"]
                    .as_array()
                    .unwrap()
                    .clone(),
            );
        }
    };
    assert_eq!(opts.len(), 1, "observer room should be excluded: {opts:?}");
    assert_eq!(opts[0]["name"], "Pickle (Main)");

    let prompt = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": "3번 가자" }]
        }
    });
    writer
        .write_all(format!("{prompt}\n").as_bytes())
        .await
        .unwrap();

    let mut texts = Vec::new();
    loop {
        let msg: Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
        if msg.get("method").and_then(Value::as_str) == Some("session/update")
            && msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        {
            texts.push(
                msg["params"]["update"]["content"]["text"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned(),
            );
        }
        if msg.get("id") == Some(&json!(2)) {
            break;
        }
    }
    let combined = texts.join("");
    assert!(
        combined.contains("OTP requested (AliExpress)"),
        "expected OTP card to be recovered via delta drain: {combined:?}"
    );
    assert_eq!(
        combined
            .matches("알리익스프레스 로그인 창부터 띄울게요.")
            .count(),
        1,
        "assistant message must not be duplicated: {combined:?}"
    );

    drop(writer);
    let _ = srv.await;
    let _ = std::fs::remove_dir_all(store.root());
}

#[tokio::test]
async fn concurrent_clients_sharing_session_store_rotate_once_without_token_reuse() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let refresh_calls = Arc::new(AtomicUsize::new(0));
    let refresh_calls_clone = refresh_calls.clone();
    let fresh_jwt = fake_jwt(600);
    let fresh_jwt_clone = fresh_jwt.clone();

    let server = MockPickleServer::start(move |method, path, body| match (method, path) {
        ("POST", "/api/login-sessions/refresh") => {
            let n = refresh_calls_clone.fetch_add(1, Ordering::SeqCst);
            let parsed: Value = serde_json::from_str(body).unwrap_or_default();
            let sent_token = parsed["login_session_token"].as_str().unwrap_or("");
            if n == 0 && sent_token == "ls_initial" {
                MockReply::json(
                    200,
                    json!({
                        "login_session_token": "ls_rotated_1",
                        "login_session_jwt": fresh_jwt_clone,
                        "expires_at": "2026-12-14T10:00:00Z",
                        "user_id": "u-1"
                    })
                    .to_string(),
                )
            } else {
                // Any second refresh with stale ls_initial must fail with 401 invalid_session.
                MockReply::json(401, r#"{"detail":"invalid_session"}"#)
            }
        }
        ("GET", "/api/sync") => MockReply::json(200, r#"{"rev":1,"rooms":[]}"#),
        _ => MockReply::json(404, r#"{"detail":"not_found"}"#),
    })
    .await;

    let store = temp_store();
    store
        .save(&AcpSession {
            login_session_token: "ls_initial".into(),
            // Already expired JWT forces both clients to refresh.
            access_token: Some(fake_jwt(-10)),
            expires_at: None,
            user_id: Some("u-1".into()),
            device_id: "DEV-SHARED".into(),
            base_url: Some(server.url.clone()),
        })
        .unwrap();

    // Two completely independent clients (simulating two OS processes / T3 Code threads + CLI)
    // constructed BEFORE either refreshes.
    let driver_a = PickleAcpDriver::new(test_config(store.clone(), server.url.clone()));
    let driver_b = PickleAcpDriver::new(test_config(store.clone(), server.url.clone()));
    let client_a = driver_a.build_client().unwrap().unwrap();
    let client_b = driver_b.build_client().unwrap().unwrap();

    let (res_a, res_b) = tokio::join!(client_a.sync(), client_b.sync());
    res_a.expect("client A sync should succeed");
    res_b.expect("client B sync should adopt rotated token from disk without reusing ls_initial");

    assert_eq!(
        refresh_calls.load(Ordering::SeqCst),
        1,
        "expected exactly one refresh across both clients"
    );
    let persisted = store.load().unwrap().unwrap();
    assert_eq!(persisted.login_session_token, "ls_rotated_1");
    assert_eq!(persisted.access_token.as_deref(), Some(fresh_jwt.as_str()));

    let _ = std::fs::remove_dir_all(store.root());
}

#[tokio::test]
async fn converts_rich_cards_attachments_handoff_plan_and_live_phone_transcript() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let handoff_polls = Arc::new(AtomicUsize::new(0));
    let handoff_polls_clone = handoff_polls.clone();

    let server = MockPickleServer::start(move |method, path, _body| {
        let base_path = path.split('?').next().unwrap_or(path);
        match (method, base_path) {
            ("GET", "/api/sync") => MockReply::json(200, sync_json()),
            ("GET", "/api/rooms/room-char-1/history") => MockReply::json(
                200,
                json!({
                    "v": 1,
                    "messages": [{
                        "role": "assistant",
                        "id": "hist-1",
                        "text": "<bubble>예약 카드야</bubble>\n\n```card\n# 점심 예약\n- **시간** 오후 1시\n```",
                        "at": 1.0,
                        "seq": 50,
                        "inline_files": {
                            "attachments/2026-12-08/menu.pdf": "https://cdn.example.com/menu.pdf?sig=1"
                        },
                        "file_meta": {
                            "attachments/2026-12-08/menu.pdf": {
                                "name": "menu.pdf",
                                "size": 10240,
                                "pages": 2
                            }
                        }
                    }],
                    "reactions": [],
                    "card_states": [],
                    "window_max_seq": 50,
                    "head_seq": 50,
                    "log_epoch": "e1",
                    "projection_version": 1,
                    "read_seq": 50
                })
                .to_string(),
            ),
            ("POST", "/api/rooms/room-char-1/messages") => MockReply::json(
                200,
                r#"{"status":"ok","responder":"character","seq":1051}"#,
            ),
            ("GET", "/api/events") => MockReply::sse(concat!(
                "event: chat\ndata: {\"v\":1,\"kind\":\"subagent\",\"role\":\"subagent\",\"id\":\"sub-1\",\"seq\":1052,\"prev_seq\":1051,\"channel\":\"chat\",\"at\":1.0,\"title\":\"식당 전화\",\"path\":\"handoffs/call-1\"}\n\n",
                "event: chat\ndata: {\"v\":1,\"kind\":\"assistant\",\"role\":\"assistant\",\"id\":\"asst-1053\",\"seq\":1053,\"at\":2.0,\"channel\":\"chat\",\"parts\":[0],\"prev_seq\":1052,\"text\":\"<bubble>예약 완료!</bubble>\\n\\n```card\\n# 확정\\n- **인원** 2명\\n```\"}\n\n",
                "event: chat\ndata: {\"v\":1,\"kind\":\"responder\",\"state\":\"chat_turn_finished\"}\n\n",
            )),
            ("GET", "/api/screens/handoffs") => {
                let n = handoff_polls_clone.fetch_add(1, Ordering::SeqCst);
                let state = if n == 0 { "running" } else { "done" };
                MockReply::json(
                    200,
                    json!({
                        "kind": "handoffs",
                        "items": [{
                            "name": "call-1",
                            "title": "식당 전화",
                            "state": state,
                            "requested_at_epoch_ms": 1000.0,
                            "time_text": "now",
                            "phone_call_id": "call-live-1"
                        }],
                        "handoff_estimate_pct": if n == 0 { 50.0 } else { 100.0 },
                        "active_items": [],
                        "recent_items": [],
                        "active_count": if n == 0 { 1 } else { 0 },
                        "recent_count": 1,
                        "sections": []
                    })
                    .to_string(),
                )
            }
            ("GET", "/api/screens/handoff") => {
                let done = handoff_polls.load(Ordering::SeqCst) > 1;
                MockReply::json(
                    200,
                    json!({
                        "kind": "handoff",
                        "state": if done { "done" } else { "running" },
                        "title": "식당 전화",
                        "requested_at_epoch_ms": 1000.0,
                        "plan_blocks": [{
                            "type": "prose",
                            "markdown": "- [x] 번호 확인\n- [ ] 전화 예약"
                        }],
                        "log_entries": [],
                        "log_nodes": []
                    })
                    .to_string(),
                )
            }
            ("GET", "/api/phone-calls/call-live-1") => MockReply::json(
                200,
                json!({
                    "kind": "phone_call",
                    "call_id": "call-live-1",
                    "title": "식당 예약 통화",
                    "subtitle_lead": "",
                    "counterpart_label": "식당",
                    "subtitle_tail": "",
                    "started_label": "now",
                    "live": true,
                    "hangup_requested": false,
                    "footer": "통화 중",
                    "lines": [{
                        "id": "l1",
                        "line_id": "l1",
                        "speaker": "me",
                        "text": "2명 예약 부탁드려요",
                        "joins_previous": false,
                        "joins_next": false
                    }],
                    "duration_s": 12
                })
                .to_string(),
            ),
            ("GET", "/api/rooms/room-char-1/history/delta") => MockReply::json(
                200,
                r#"{"v":1,"items":[],"reactions":[],"card_states":[],"next_after":1053,"has_more":false,"head_seq":1053,"log_epoch":"e1","projection_version":1,"read_seq":1053}"#,
            ),
            ("PUT", "/api/rooms/room-char-1/read") => MockReply::json(200, r#"{"status":"ok"}"#),
            _ => MockReply::json(404, r#"{"detail":"not_found"}"#),
        }
    })
    .await;

    let store = temp_store();
    store
        .save(&AcpSession {
            login_session_token: "ls_rich".into(),
            access_token: Some(fake_jwt(3600)),
            expires_at: None,
            user_id: Some("u-rich".into()),
            device_id: "DEV-RICH".into(),
            base_url: Some(server.url.clone()),
        })
        .unwrap();

    let driver = Arc::new(PickleAcpDriver::new(test_config(
        store.clone(),
        server.url.clone(),
    )));

    let (client_in, server_in) = tokio::io::duplex(65536);
    let (server_out, client_out) = tokio::io::duplex(65536);
    let srv = tokio::spawn(serve_io(driver, BufReader::new(server_in), server_out));
    let mut writer = client_in;
    let mut reader = BufReader::new(client_out).lines();

    let mut responses = Vec::new();
    for (req_id, req) in [
        (
            1,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}),
        ),
        (
            2,
            json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"room-char-1","cwd":"."}}),
        ),
        (
            3,
            json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"room-char-1","prompt":[{"type":"text","text":"식당 예약해줘"}]}}),
        ),
    ] {
        writer
            .write_all(format!("{req}\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();
        while let Ok(Some(line)) = reader.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            let done = msg.get("id") == Some(&json!(req_id));
            responses.push(msg);
            if done {
                break;
            }
        }
    }

    let updates: Vec<&Value> = responses
        .iter()
        .filter(|m| m.get("method").and_then(Value::as_str) == Some("session/update"))
        .filter_map(|m| m.get("params").and_then(|p| p.get("update")))
        .collect();

    assert!(
        updates
            .iter()
            .any(|u| u.get("sessionUpdate").and_then(Value::as_str) == Some("session_info_update")),
        "expected session_info_update: {updates:#?}"
    );
    let all_text: String = updates
        .iter()
        .filter(|u| u.get("sessionUpdate").and_then(Value::as_str) == Some("agent_message_chunk"))
        .filter_map(|u| {
            u.get("content")
                .filter(|c| c.get("type").and_then(Value::as_str) == Some("text"))
                .and_then(|c| c.get("text"))
                .and_then(Value::as_str)
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        all_text.contains("### 점심 예약"),
        "missing history card title: {all_text}"
    );
    assert!(
        all_text.contains("- **시간:** 오후 1시"),
        "missing history card field: {all_text}"
    );
    assert!(
        all_text.contains("### 확정"),
        "missing live card title: {all_text}"
    );
    assert!(
        !all_text.contains("```card"),
        "raw card fence leaked: {all_text}"
    );

    assert!(
        updates.iter().any(|u| {
            u.get("sessionUpdate").and_then(Value::as_str) == Some("agent_message_chunk")
                && u.get("content")
                    .and_then(|c| c.get("type"))
                    .and_then(Value::as_str)
                    == Some("resource_link")
                && u.get("content")
                    .and_then(|c| c.get("name"))
                    .and_then(Value::as_str)
                    == Some("menu.pdf")
        }),
        "expected resource_link for menu.pdf: {updates:#?}"
    );

    assert!(
        updates
            .iter()
            .any(|u| u.get("sessionUpdate").and_then(Value::as_str) == Some("plan")),
        "expected ACP plan update from handoff: {updates:#?}"
    );

    assert!(
        updates.iter().any(|u| {
            u.get("sessionUpdate").and_then(Value::as_str) == Some("tool_call_update")
                && u.to_string().contains("2명 예약 부탁드려요")
        }),
        "expected live phone call transcript in tool_call_update: {updates:#?}"
    );

    drop(writer);
    let _ = srv.await;
    let _ = std::fs::remove_dir_all(store.root());
}
