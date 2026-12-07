mod mock_server;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use mock_server::{MockServer, Reply};
use openpickle_api::attachment::AttachmentFile;
use openpickle_api::{
    ClientOptions, Credentials, EndPhoneCallOptions, Error, KakaoLoginOutcome, LoginSession,
    Method, PickleClient, ReplyTo, RequestOptions, SendMessageOptions, decode_access_token,
};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};

fn jwt(exp_in: i64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let claims = format!(
        r#"{{"sub":"user-live-test","sid":"sid-test","iat":{now},"exp":{},"sexp":{}}}"#,
        now + exp_in,
        now + 604800
    );
    format!(
        "eyJhbGciOiJFUzI1NiJ9.{}.c2ln",
        URL_SAFE_NO_PAD.encode(claims)
    )
}

fn client(server: &MockServer, credentials: Credentials) -> PickleClient {
    PickleClient::new(ClientOptions {
        credentials,
        base_url: Some(server.url()),
        ..ClientOptions::default()
    })
    .unwrap()
}

const SYNC: &str = r#"{"rooms":[],"rev":4}"#;

#[tokio::test]
async fn raw_authorization_bypasses_credential_lookup_and_session_retry() {
    let server = MockServer::start(|request| {
        assert_eq!(request.path, "/api/sync");
        assert_eq!(request.header("authorization"), Some("Bearer explicit"));
        Reply::json(401, r#"{"detail":"token_expired"}"#)
    })
    .await;
    for credentials in [
        Credentials::SignedOut,
        Credentials::LoginSession(LoginSession::new("ls_fixture", |_| {
            panic!("an explicit bearer must not rotate the managed session")
        })),
    ] {
        let pickle = client(&server, credentials);
        let mut options = RequestOptions::default();
        options
            .headers
            .insert(AUTHORIZATION, HeaderValue::from_static("Bearer explicit"));
        let error = pickle
            .send(Method::GET, "/api/sync", options)
            .await
            .unwrap_err();
        let api = error.api().unwrap();
        assert_eq!(
            (api.status, api.detail.as_deref()),
            (401, Some("token_expired"))
        );
        assert_eq!(server.take().len(), 1);
    }
}

#[tokio::test]
async fn login_session_refreshes_once_for_concurrent_requests() {
    let refreshes = Arc::new(AtomicUsize::new(0));
    let access = jwt(300);
    let server = MockServer::start({
        let refreshes = refreshes.clone();
        let access = access.clone();
        move |request| {
            if request.path == "/api/login-sessions/refresh" {
                let n = refreshes.fetch_add(1, Ordering::SeqCst) + 1;
                let body = format!(
                    r#"{{"login_session_jwt":"{access}","expires_at":"2026-11-23T00:00:00Z","login_session_token":"ls_next_{n}"}}"#
                );
                // Slow, so the other requests arrive while the refresh is in flight.
                Reply { delay: Duration::from_millis(100), ..Reply::json(200, body) }
            } else {
                Reply::json(200, SYNC)
            }
        }
    })
    .await;

    let rotated = Arc::new(Mutex::new(Vec::new()));
    let session = LoginSession::new("ls_first", {
        let rotated = rotated.clone();
        move |refresh| {
            rotated
                .lock()
                .unwrap()
                .push(refresh.login_session_token.clone());
            Ok(())
        }
    });
    let pickle = client(&server, Credentials::LoginSession(session));

    let calls = (0..8).map(|_| {
        let pickle = pickle.clone();
        tokio::spawn(async move { pickle.sync().await })
    });
    for call in calls {
        assert_eq!(call.await.unwrap().unwrap().rev, 4);
    }
    pickle.sync().await.unwrap();

    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    assert_eq!(*rotated.lock().unwrap(), ["ls_next_1"]);
    let requests = server.take();
    let refresh = &requests[0];
    assert_eq!(refresh.path, "/api/login-sessions/refresh");
    assert_eq!(refresh.body, br#"{"login_session_token":"ls_first"}"#);
    assert_eq!(refresh.header("authorization"), None);
    assert_eq!(refresh.header("x-pickle-login-session-rotation"), Some("1"));
    let bearer = format!("Bearer {access}");
    assert_eq!(requests.len(), 10);
    assert!(
        requests[1..]
            .iter()
            .all(|r| r.path == "/api/sync" && r.header("authorization") == Some(&bearer))
    );
}

#[tokio::test]
async fn seeded_access_token_skips_the_first_refresh_and_expired_one_rotates() {
    let server = MockServer::start(|request| {
        if request.path == "/api/login-sessions/refresh" {
            Reply::json(401, r#"{"detail":"session_not_found"}"#)
        } else {
            Reply::json(200, SYNC)
        }
    })
    .await;
    let fresh = LoginSession::new("ls_a", |_| Ok(())).with_access_token(jwt(300));
    client(&server, Credentials::LoginSession(fresh))
        .sync()
        .await
        .unwrap();
    assert_eq!(server.take().len(), 1);

    // Less than a minute left: the client refreshes first, and a failed refresh fails the call.
    let stale = LoginSession::new("ls_b", |_| Ok(())).with_access_token(jwt(30));
    let error = client(&server, Credentials::LoginSession(stale))
        .sync()
        .await
        .unwrap_err();
    let api = error.api().expect("an API error");
    assert_eq!(
        (api.path.as_str(), api.status, api.detail.as_deref()),
        (
            "/api/login-sessions/refresh",
            401,
            Some("session_not_found")
        )
    );
    assert_eq!(server.take().len(), 1, "the sync was not sent");
}

/// A server that answers every refresh with a fresh access token and counts them.
async fn refreshing_server(
    refreshes: Arc<AtomicUsize>,
    sync: impl Fn(&str) -> Reply + Send + Sync + 'static,
) -> MockServer {
    MockServer::start(move |request| {
        if request.path == "/api/login-sessions/refresh" {
            let n = refreshes.fetch_add(1, Ordering::SeqCst) + 1;
            // Each refresh issues a different token: the expiry differs by a second.
            let access = jwt(300 + n as i64);
            Reply::json(
                200,
                format!(
                    r#"{{"login_session_jwt":"{access}","expires_at":"2026-11-23T00:00:00Z","login_session_token":"ls_next_{n}"}}"#
                ),
            )
        } else {
            sync(request.header("authorization").unwrap_or_default())
        }
    })
    .await
}

#[tokio::test]
async fn a_rotation_that_could_not_be_stored_is_stored_before_anything_else() {
    let refreshes = Arc::new(AtomicUsize::new(0));
    let server = refreshing_server(refreshes.clone(), |_| Reply::json(200, SYNC)).await;
    let stored = Arc::new(Mutex::new(Vec::new()));
    let disk_full = Arc::new(AtomicUsize::new(1));
    let session = LoginSession::new("ls_first", {
        let (stored, disk_full) = (stored.clone(), disk_full.clone());
        move |refresh| {
            if disk_full.load(Ordering::SeqCst) == 1 {
                return Err(std::io::Error::other("disk full"));
            }
            stored
                .lock()
                .unwrap()
                .push(refresh.login_session_token.clone());
            Ok(())
        }
    });
    let pickle = client(&server, Credentials::LoginSession(session));

    // The server spent `ls_first`, but the new token did not reach the disk: the call fails and
    // the access token that came with it is not used.
    assert!(matches!(pickle.sync().await, Err(Error::Rotate(_))));
    assert!(matches!(pickle.sync().await, Err(Error::Rotate(_))));
    assert!(
        server
            .take()
            .iter()
            .all(|request| request.path == "/api/login-sessions/refresh")
    );

    // Once the disk works, the same refresh is stored. No second token was spent meanwhile.
    disk_full.store(0, Ordering::SeqCst);
    assert_eq!(pickle.sync().await.unwrap().rev, 4);
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    assert_eq!(*stored.lock().unwrap(), ["ls_next_1"]);
}

#[tokio::test]
async fn closing_drains_an_in_flight_rotation_without_sending_the_waiting_request() {
    for cancel_request in [false, true] {
        let begun = Arc::new(tokio::sync::Notify::new());
        let server = MockServer::start({
            let begun = begun.clone();
            move |request| {
                if request.path != "/api/login-sessions/refresh" {
                    return Reply::json(200, SYNC);
                }
                begun.notify_one();
                let access = jwt(300);
                let mut reply = Reply::json(
                    200,
                    format!(
                        r#"{{"login_session_jwt":"{access}","expires_at":"2026-11-23T00:00:00Z","login_session_token":"ls_next"}}"#
                    ),
                );
                reply.delay = Duration::from_millis(30);
                reply
            }
        })
        .await;
        let stored = Arc::new(AtomicUsize::new(0));
        let session = LoginSession::new("ls_first", {
            let stored = stored.clone();
            move |_| {
                stored.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        });
        let pickle = client(&server, Credentials::LoginSession(session));
        let read = tokio::spawn({
            let pickle = pickle.clone();
            async move { pickle.sync().await }
        });
        tokio::time::timeout(Duration::from_secs(2), begun.notified())
            .await
            .expect("local server did not receive the refresh");
        if cancel_request {
            read.abort();
        }
        pickle.close_login_session().await.unwrap();
        if cancel_request {
            assert!(matches!(read.await, Err(error) if error.is_cancelled()));
        } else {
            assert!(matches!(read.await.unwrap(), Err(Error::SignedOut)));
        }
        assert_eq!(stored.load(Ordering::SeqCst), 1);
        assert!(matches!(pickle.sync().await, Err(Error::SignedOut)));
        assert_eq!(server.take().len(), 1);
    }
}

#[tokio::test]
async fn a_token_the_server_calls_expired_is_refreshed_once_and_the_request_repeated() {
    let refreshes = Arc::new(AtomicUsize::new(0));
    // The seeded token looks valid to this clock, but the server rejects it.
    let seeded = jwt(300);
    let rejected = format!("Bearer {seeded}");
    let server = refreshing_server(refreshes.clone(), move |authorization| {
        if authorization == rejected {
            Reply::json(401, r#"{"detail":"token_expired"}"#)
        } else {
            Reply::json(200, SYNC)
        }
    })
    .await;
    let session = LoginSession::new("ls_first", |_| Ok(())).with_access_token(seeded);
    let pickle = client(&server, Credentials::LoginSession(session));

    assert_eq!(pickle.sync().await.unwrap().rev, 4);
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    let paths: Vec<String> = server
        .take()
        .into_iter()
        .map(|request| request.path)
        .collect();
    assert_eq!(
        paths,
        ["/api/sync", "/api/login-sessions/refresh", "/api/sync"]
    );
}

#[tokio::test]
async fn a_search_sends_the_query_encoded_and_reads_the_matching_runs() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/api/screens/message-search" => Reply::json(
            200,
            r#"{"kind":"message-search","items":[{"id":"chat:42","kind":"chat","segments":[{"text":"내일 ","match":false},{"text":"비","match":true},{"text":" 온대요","match":false}],"label":"Chat","date_label":"Nov 16","room_id":"","call_id":"","seq":42,"line_id":""},{"id":"call:7","kind":"call","segments":[],"label":"Call","date_label":"Nov 2"}]}"#,
        ),
        _ => Reply::json(404, "{}"),
    })
    .await;
    let pickle = client(&server, Credentials::AccessToken("token".into()));

    let found = pickle.search_messages("비 & 눈").await.unwrap();
    assert_eq!(server.take()[0].query, "query=%EB%B9%84%20%26%20%EB%88%88");
    let first = &found.items[0];
    assert_eq!((first.id.as_str(), first.seq), ("chat:42", 42));
    let matching: Vec<&str> = first
        .segments
        .iter()
        .filter(|segment| segment.is_match)
        .map(|segment| segment.text.as_str())
        .collect();
    assert_eq!(matching, ["비"]);
    // A kind that was never captured may leave out where the result is.
    assert_eq!(
        (found.items[1].seq, found.items[1].room_id.as_str()),
        (0, "")
    );
}

#[tokio::test]
async fn an_offer_is_asked_for_with_its_text_and_its_id() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/api/screens/explore-sections" => Reply::json(
            200,
            r#"{"kind":"explore-sections","areas":["home"],"popular_ids":["o1"],"sections":[{"section_id":"popular","title":"Popular lately","items":[{"offer_id":"o1","title":"I'll water your plants.","detail":"Every other day.","cta_label":"Water my plants","icon_image":"https://example.com/o1.png","icon_symbol":"house","area":"home","accepted_users_label":"12 people asked for this","steps":["You say which plants","I water them"],"areas":["home"]}],"preview_count":3,"expand_count":0,"areas":["home"]}],"more_items":[],"ranked_items":[{"offer_id":"o1","section_id":"popular","title":"I'll water your plants.","detail":"Every other day.","cta_label":"Water my plants","icon_image":"https://example.com/o1.png","icon_symbol":"house","area":"home","areas":["home"],"accepted_users_label":""}]}"#,
        ),
        "/api/offers/impressions" => Reply::json(200, "{}"),
        "/api/rooms/room/messages" => {
            Reply::json(200, r#"{"status":"ok","responder":"character","seq":null}"#)
        }
        _ => Reply::json(404, "{}"),
    })
    .await;
    let pickle = client(&server, Credentials::AccessToken("token".into()));

    let explore = pickle.get_explore_sections().await.unwrap();
    let offer = &explore.sections[0].items[0];
    assert_eq!(offer.steps.len(), 2);
    // Ranked offers come without their steps and name their section.
    let ranked = &explore.ranked_items[0];
    assert_eq!(
        (ranked.steps.len(), ranked.section_id.as_deref()),
        (0, Some("popular"))
    );

    pickle
        .report_offer_impressions(std::slice::from_ref(&offer.offer_id))
        .await
        .unwrap();
    let options = SendMessageOptions {
        client_msg_id: Some("m1".into()),
        context: Some(openpickle_api::MessageContext::offer(&offer.offer_id)),
        ..Default::default()
    };
    pickle
        .send_message("room", &offer.cta_label, options)
        .await
        .unwrap();

    let sent: Vec<serde_json::Value> = server.take()[1..]
        .iter()
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect();
    assert_eq!(sent[0], serde_json::json!({ "offer_ids": ["o1"] }));
    assert_eq!(
        sent[1],
        serde_json::json!({
            "text": "Water my plants",
            "client_msg_id": "m1",
            "in_call": false,
            "context": { "kind": "offer", "id": "o1" },
        })
    );
}

#[tokio::test]
async fn send_message_only_includes_reply_to_when_set() {
    let server =
        MockServer::start(|_| Reply::json(200, r#"{"status":"ok","responder":"chat","seq":null}"#))
            .await;
    let pickle = client(&server, Credentials::AccessToken("synthetic-token".into()));

    pickle
        .send_message(
            "room",
            "Hello",
            SendMessageOptions {
                client_msg_id: Some("m1".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    pickle
        .send_message(
            "room",
            "That works",
            SendMessageOptions {
                client_msg_id: Some("m2".into()),
                reply_to: Some(ReplyTo {
                    target_id: "example-target".into(),
                    part: 1,
                    text: "See you tomorrow".into(),
                    role: "assistant".into(),
                    kind: None,
                    path: None,
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let sent: Vec<serde_json::Value> = server
        .take()
        .iter()
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect();
    assert_eq!(
        sent,
        [
            serde_json::json!({ "text": "Hello", "client_msg_id": "m1", "in_call": false }),
            serde_json::json!({
                "text": "That works",
                "client_msg_id": "m2",
                "in_call": false,
                "reply_to": {
                    "target_id": "example-target",
                    "part": 1,
                    "text": "See you tomorrow",
                    "role": "assistant",
                },
            }),
        ]
    );
}

#[tokio::test]
async fn handoff_reads_progress_with_open_node_kinds_and_encodes_the_name() {
    let server = MockServer::start(|_| {
        Reply::json(
            200,
            r###"{"kind":"handoff","state":"running","title":"🧭 Plan a day trip","requested_at_epoch_ms":1700000000000.0,"latest_log_text":"Comparing routes","latest_log_kind":"web","handoff_estimate_pct":50,"plan_blocks":[{"type":"prose","markdown":"## Plan\nCompare two routes."}],"log_entries":[],"log_nodes":[{"kind":"future_kind","text":"Checking an option"},{"kind":"report","text":"A useful result"}]}"###,
        )
    })
    .await;
    let pickle = client(&server, Credentials::AccessToken("synthetic-token".into()));

    let handoff = pickle.get_handoff("day trip/서울?").await.unwrap();

    assert_eq!(handoff.state, "running");
    assert_eq!(
        handoff.plan_blocks[0].markdown.as_deref(),
        Some("## Plan\nCompare two routes.")
    );
    assert_eq!(handoff.log_nodes[0].kind, "future_kind");
    assert_eq!(
        handoff.log_nodes[1].text.as_deref(),
        Some("A useful result")
    );
    let request = &server.take()[0];
    assert_eq!(request.path, "/api/screens/handoff");
    assert_eq!(request.query, "name=day%20trip%2F%EC%84%9C%EC%9A%B8%3F");
}

#[tokio::test]
async fn phone_calls_read_live_ending_and_completed_shapes_and_encode_the_id() {
    let line = r#"{"id":"line-1","line_id":"line-1","speaker":"me","text":"Synthetic transcript line","keys":"12#","joins_previous":false,"joins_next":false}"#;
    let server = MockServer::start(move |request| {
        let (state, lifecycle) = match request.path.as_str() {
            "/api/phone-calls/live%2Fid%20%3F" => (
                r#""live":true,"hangup_requested":false,"footer":"Call in progress""#,
                r#""started_at_epoch_ms":1700000000000.0"#,
            ),
            "/api/phone-calls/ending-id" => (
                r#""live":true,"hangup_requested":true,"footer":"Ending call""#,
                r#""started_at_epoch_ms":1700000000000.0,"answered_at_epoch_ms":1700000001000.0"#,
            ),
            "/api/phone-calls/completed-id" => (
                r#""live":false,"hangup_requested":false,"footer":"Call ended""#,
                r#""started_at_epoch_ms":1700000000000.0,"answered_at_epoch_ms":1700000001000.0,"ended_at_epoch_ms":1700000061000.0,"duration_s":60,"outcome":"answered""#,
            ),
            _ => return Reply::json(404, "{}"),
        };
        Reply::json(
            200,
            format!(
                r#"{{"kind":"phone_call","call_id":"synthetic-call","title":"Active call","subtitle_lead":"Speaking with","counterpart_label":"Example contact","subtitle_tail":"","started_label":"Now",{state},"lines":[{line}],{lifecycle}}}"#,
            ),
        )
    })
    .await;
    let pickle = client(&server, Credentials::AccessToken("synthetic-token".into()));

    let live = pickle.get_phone_call("live/id ?").await.unwrap();
    let ending = pickle.get_phone_call("ending-id").await.unwrap();
    let completed = pickle.get_phone_call("completed-id").await.unwrap();

    assert!(live.live && !live.hangup_requested);
    assert!(live.answered_at_epoch_ms.is_none());
    assert_eq!(live.lines[0].keys.as_deref(), Some("12#"));
    assert!(ending.live && ending.hangup_requested);
    assert!(ending.answered_at_epoch_ms.is_some());
    assert!(!completed.live && !completed.hangup_requested);
    assert_eq!(
        (completed.duration_s, completed.outcome.as_deref()),
        (Some(60), Some("answered"))
    );
    assert_eq!(server.take()[0].path, "/api/phone-calls/live%2Fid%20%3F");
}

#[tokio::test]
async fn ending_a_phone_call_preserves_the_retry_action_id_and_false_in_call() {
    let server = MockServer::start(|_| Reply::json(200, r#"{"status":"ok"}"#)).await;
    let pickle = client(&server, Credentials::AccessToken("synthetic-token".into()));
    let options = EndPhoneCallOptions {
        action_id: Some("stable-action".into()),
        in_call: false,
    };

    assert_eq!(
        pickle
            .end_phone_call("synthetic-call", options)
            .await
            .unwrap()
            .status,
        "ok"
    );
    let request = &server.take()[0];
    assert_eq!(
        (request.method.as_str(), request.path.as_str()),
        ("POST", "/api/actions")
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&request.body).unwrap(),
        serde_json::json!({
            "action_id": "stable-action",
            "in_call": false,
            "payload": { "call_id": "synthetic-call" },
            "kind": "end_phone_call",
        })
    );
}

#[tokio::test]
async fn history_pages_go_back_and_thumbnails_are_asked_for_by_encoded_path() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/api/rooms/room/history/page" => Reply::json(
            200,
            r#"{"v":1,"messages":[{"role":"user","id":"m","text":"사진","at":1.0,"seq":40,"attachments":["attachments/2026-11-05/봄 소풍.jpg"],"image_meta":{"attachments/2026-11-05/봄 소풍.jpg":{"w":1200,"h":900,"blurhash":"LEHV6nWB2yk8"}}}],"reactions":[],"card_states":[],"has_more":true,"next_before":40}"#,
        ),
        _ => Reply {
            content_type: "image/jpeg".into(),
            ..Reply::json(200, "jpeg bytes")
        },
    })
    .await;
    let pickle = client(&server, Credentials::AccessToken("token".into()));

    let page = pickle.get_history_page("room", 100, 250).await.unwrap();
    let path = &page.messages[0].attachments.as_ref().unwrap()[0];
    assert_eq!((page.has_more, page.next_before), (true, 40));
    let thumbnail = pickle.get_attachment_thumbnail(path).await.unwrap();
    assert_eq!(&thumbnail[..], b"jpeg bytes");

    let requests = server.take();
    assert_eq!(requests[0].query, "limit=250&before_seq=100");
    // Each part of the path is encoded on its own; the slashes between them stay.
    assert_eq!(
        requests[1].path,
        "/api/attachments/attachments/2026-11-05/%EB%B4%84%20%EC%86%8C%ED%92%8D.jpg/thumbnail"
    );
    // Pictures are loaded with the token and without the app's identity, as the app does.
    assert_eq!(requests[1].header("authorization"), Some("Bearer token"));
    assert!(requests[0].header("x-client-version").is_some());
    assert!(requests[1].header("x-client-version").is_none());
}

#[tokio::test]
async fn an_attachment_itself_is_asked_for_by_its_encoded_path_without_a_suffix() {
    let server = MockServer::start(|_| Reply {
        content_type: "application/pdf".into(),
        ..Reply::json(200, "%PDF-1.7 made-up bytes")
    })
    .await;
    let pickle = client(&server, Credentials::AccessToken("token".into()));

    let file = pickle
        .get_attachment("attachments/2026-11-05/여행 계획 v2.pdf")
        .await
        .unwrap();

    assert_eq!(&file[..], b"%PDF-1.7 made-up bytes");
    let request = &server.take()[0];
    assert_eq!(
        request.path,
        "/api/attachments/attachments/2026-11-05/%EC%97%AC%ED%96%89%20%EA%B3%84%ED%9A%8D%20v2.pdf"
    );
    // Like its thumbnail, the file is loaded with the token alone.
    assert_eq!(request.header("authorization"), Some("Bearer token"));
    assert!(request.header("x-client-version").is_none());
}

#[tokio::test]
async fn api_errors_carry_status_detail_and_body() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/api/device/location/token" => Reply::json(409, r#"{"detail":"location_disabled"}"#),
        _ => Reply {
            content_type: "text/plain".into(),
            ..Reply::json(502, "bad gateway")
        },
    })
    .await;
    let pickle = client(&server, Credentials::AccessToken("token".into()));

    let error = pickle.request_location_token().await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "POST /api/device/location/token failed with 409: location_disabled"
    );
    let api = error.api().unwrap();
    assert_eq!(api.method, "POST");
    assert_eq!(api.detail.as_deref(), Some("location_disabled"));
    assert_eq!(&api.body[..], br#"{"detail":"location_disabled"}"#);

    let error = pickle.sync().await.unwrap_err();
    let api = error.api().unwrap();
    assert_eq!(
        (api.status, api.detail.as_deref(), &api.body[..]),
        (502, None, &b"bad gateway"[..])
    );
}

#[tokio::test]
async fn signed_out_client_sends_no_bearer_request() {
    let server = MockServer::start(|_| Reply::json(200, "{}")).await;
    let pickle = client(&server, Credentials::SignedOut);
    assert!(matches!(pickle.sync().await, Err(Error::SignedOut)));
    assert!(server.take().is_empty());
}

#[tokio::test]
async fn request_options_merge_into_the_generated_request() {
    let server = MockServer::start(|_| Reply::json(200, "{}")).await;
    let pickle = client(&server, Credentials::AccessToken("generated".into()));

    // Query options join a path that already has a query; commas stay unescaped.
    let options = RequestOptions {
        query: vec![("scopes".into(), "a,b".into())],
        ..Default::default()
    };
    pickle
        .request::<serde_json::Value>(Method::GET, "/api/profile?region=KR", options)
        .await
        .unwrap();

    // A header override replaces the generated header instead of joining it.
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer override"));
    let options = RequestOptions {
        headers,
        ..Default::default()
    };
    pickle
        .request::<serde_json::Value>(Method::GET, "/api/sync", options)
        .await
        .unwrap();

    let requests = server.take();
    assert_eq!(
        (requests[0].path.as_str(), requests[0].query.as_str()),
        ("/api/profile", "region=KR&scopes=a,b")
    );
    let authorization: Vec<&str> = requests[1]
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .map(|(_, value)| value.as_str())
        .collect();
    assert_eq!(authorization, ["Bearer override"]);
}

#[test]
fn token_claims_are_read_as_utf8() {
    let claims = r#"{"sub":"피클","sid":"s","iat":1,"exp":2,"sexp":3}"#;
    let token = format!("Bearer h.{}.s", URL_SAFE_NO_PAD.encode(claims));
    assert_eq!(decode_access_token(&token).unwrap().sub, "피클");
}

#[tokio::test]
async fn kakao_and_sms_issue_the_same_session_without_bearer_or_app_proof() {
    let server = MockServer::start(|_| Reply::json(200,
        r#"{"status":"ok","user_id":"fixture-user","login_session_token":"fixture-session","login_session_jwt":"fixture-jwt","expires_at":"2030-01-01T00:00:00Z"}"#
    )).await;
    let pickle = client(&server, Credentials::default());
    let kakao = pickle
        .login_with_kakao_id_token("fixture-id")
        .await
        .unwrap();
    let KakaoLoginOutcome::Issued(kakao) = kakao else {
        panic!("expected an issued session");
    };
    let sms = pickle.verify_phone_code("pending", "123456").await.unwrap();
    assert_eq!(kakao.status, sms.status);
    assert_eq!(kakao.user_id, sms.user_id);
    assert_eq!(kakao.login_session_token, sms.login_session_token);
    assert_eq!(kakao.login_session_jwt, sms.login_session_jwt);
    assert_eq!(kakao.expires_at, sms.expires_at);
    let calls = server.take();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&calls[0].body).unwrap(),
        serde_json::json!({"provider":"kakao","kind":"id_token","id_token":"fixture-id"})
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&calls[1].body).unwrap(),
        serde_json::json!({"pending_id":"pending","code":"123456","kind":"phone_code"})
    );
    for call in calls {
        assert_eq!(call.path, "/api/login-sessions");
        assert_eq!(call.header("authorization"), None);
        assert_eq!(call.header("x-pickle-sign-in-flow"), Some("2"));
    }
}

#[tokio::test]
async fn raw_upload_redirects_never_reach_the_destination() {
    let destination =
        MockServer::start(|_| Reply::json(200, r#"{"status":"ok","ref":"other"}"#)).await;
    let file = AttachmentFile::new("note.txt", b"private bytes".as_slice()).unwrap();
    for status in [302, 307, 308] {
        let location = destination.url();
        let origin = MockServer::start(move |_| Reply {
            location: Some(location.clone()),
            ..Reply::json(status, "")
        })
        .await;
        let options = ClientOptions {
            credentials: Credentials::AccessToken("test".into()),
            base_url: Some(origin.url()),
            ..ClientOptions::default()
        };
        let mut headers = HeaderMap::new();
        headers.insert("x-custom-transport", HeaderValue::from_static("yes"));
        let builder = reqwest::Client::builder()
            .default_headers(headers)
            .no_proxy();
        for pickle in [
            PickleClient::new(options.clone()).unwrap(),
            PickleClient::new_with_http_builder(options.clone(), builder).unwrap(),
        ] {
            let error = pickle.upload_attachment(&file, "u").await.unwrap_err();
            assert_eq!(error.api().unwrap().status, status);
        }
        let uploads = origin.take();
        assert_eq!(uploads.len(), 2);
        assert!(
            uploads
                .iter()
                .all(|upload| upload.body == file.bytes().as_ref())
        );
        assert_eq!(uploads[1].header("x-custom-transport"), Some("yes"));
        assert!(destination.take().is_empty());

        let prebuilt = PickleClient::new(ClientOptions {
            http: Some(reqwest::Client::new()),
            ..options
        })
        .unwrap();
        assert!(matches!(
            prebuilt.upload_attachment(&file, "u").await,
            Err(Error::UploadTransport)
        ));
        assert!(origin.take().is_empty());
    }
}

#[tokio::test]
async fn uploads_register_and_release_an_attachment_as_the_app_does() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/api/attachments" => Reply::json(
            200,
            r#"{"status":"ok","ref":"attachments/2026-12-04/photo-test-0f1e.jpg"}"#,
        ),
        _ => Reply::json(200, r#"{"status":"ok"}"#),
    })
    .await;
    let pickle = client(&server, Credentials::AccessToken("synthetic-token".into()));
    let file = AttachmentFile::new("봄 소풍.jpg", b"JPEG".to_vec()).unwrap();

    let uploaded = pickle.upload_attachment(&file, "u-1").await.unwrap();
    pickle
        .register_pending_attachment(&uploaded.reference, "u-1")
        .await
        .unwrap();
    pickle.release_pending_attachment("u-1").await.unwrap();

    assert_eq!(
        uploaded.reference,
        "attachments/2026-12-04/photo-test-0f1e.jpg"
    );
    let [upload, pending, release] = &server.take()[..] else {
        panic!("three requests");
    };
    assert_eq!(
        (
            upload.method.as_str(),
            upload.path.as_str(),
            upload.query.as_str()
        ),
        (
            "POST",
            "/api/attachments",
            "filename=%EB%B4%84%20%EC%86%8C%ED%92%8D.jpg&upload_id=u-1"
        )
    );
    assert_eq!(upload.body, b"JPEG");
    assert_eq!(upload.header("content-type"), Some("image/jpeg"));
    assert_eq!(upload.header("upload-complete"), Some("?1"));
    assert_eq!(upload.header("upload-draft-interop-version"), Some("6"));
    assert_eq!(
        upload.header("authorization"),
        Some("Bearer synthetic-token")
    );
    assert_eq!(upload.header("x-client-version"), None);

    assert_eq!(
        (pending.method.as_str(), pending.path.as_str()),
        ("POST", "/api/attachments/pending")
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&pending.body).unwrap(),
        serde_json::json!({ "ref": "attachments/2026-12-04/photo-test-0f1e.jpg", "upload_id": "u-1" })
    );
    assert_eq!(
        (
            release.method.as_str(),
            release.path.as_str(),
            release.body.len()
        ),
        ("DELETE", "/api/attachments/pending/u-1", 0)
    );
}

#[tokio::test]
async fn send_message_only_includes_attachments_when_there_are_some() {
    let server =
        MockServer::start(|_| Reply::json(200, r#"{"status":"ok","responder":"chat","seq":null}"#))
            .await;
    let pickle = client(&server, Credentials::AccessToken("synthetic-token".into()));
    for attachments in [Vec::new(), vec!["attachments/2026-12-04/a.png".to_owned()]] {
        let options = SendMessageOptions {
            client_msg_id: Some("m".into()),
            attachments,
            ..Default::default()
        };
        pickle.send_message("room", "", options).await.unwrap();
    }

    let sent: Vec<serde_json::Value> = server
        .take()
        .iter()
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect();
    assert_eq!(
        sent[0],
        serde_json::json!({ "text": "", "client_msg_id": "m", "in_call": false })
    );
    assert_eq!(
        sent[1],
        serde_json::json!({
            "text": "",
            "client_msg_id": "m",
            "in_call": false,
            "attachments": ["attachments/2026-12-04/a.png"],
        })
    );
}

#[tokio::test]
async fn a_sent_document_is_listed_under_files() {
    let server = MockServer::start(|_| {
        Reply::json(
            200,
            r#"{"v":1,"messages":[{"role":"user","id":"m","text":"보고서\n[file attached: attachments/2026-12-04/보고서-0f1e.pdf]","at":1.0,"seq":40,"files":["attachments/2026-12-04/보고서-0f1e.pdf"],"file_meta":{"attachments/2026-12-04/보고서-0f1e.pdf":{"name":"보고서-0f1e.pdf","size":193,"pages":1}}}],"reactions":[],"card_states":[],"has_more":false,"next_before":40}"#,
        )
    })
    .await;
    let pickle = client(&server, Credentials::AccessToken("synthetic-token".into()));

    let page = pickle.get_history_page("room", 41, 10).await.unwrap();

    assert_eq!(
        page.messages[0].files.as_deref(),
        Some(&["attachments/2026-12-04/보고서-0f1e.pdf".to_owned()][..])
    );
}

#[tokio::test]
async fn kakao_preserves_identity_ticket_when_pickle_requires_phone_verification() {
    let server = MockServer::start(|_| {
        Reply::json(
            200,
            r#"{"status":"phone_verification_required","identity_ticket":"fixture-ticket"}"#,
        )
    })
    .await;
    let pickle = client(&server, Credentials::default());

    let outcome = pickle
        .login_with_kakao_id_token("fixture-id")
        .await
        .unwrap();

    let KakaoLoginOutcome::PhoneVerificationRequired { identity_ticket } = outcome else {
        panic!("expected phone verification");
    };
    assert_eq!(identity_ticket, "fixture-ticket");
    assert_eq!(server.take().len(), 1);
}

#[test]
fn kakao_phone_verification_requires_an_identity_ticket() {
    let response = r#"{"status":"phone_verification_required","user_id":"fixture-user","login_session_token":"fixture-session","login_session_jwt":"fixture-jwt","expires_at":"2030-01-01T00:00:00Z"}"#;
    assert!(serde_json::from_str::<KakaoLoginOutcome>(response).is_err());
}

#[tokio::test]
async fn answer_chat_request_and_live_view_hit_expected_paths() {
    let server =
        MockServer::start(
            |request| match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/api/chat/requests/req-42/answer") => {
                    Reply::json(200, r#"{"status":"ok"}"#)
                }
                ("GET", "/api/chat/requests/req-42/live-view") => {
                    Reply::json(200, r#"{"url":"https://live.example/req-42"}"#)
                }
                _ => Reply::json(404, r#"{"detail":"not_found"}"#),
            },
        )
        .await;
    let pickle = client(&server, Credentials::AccessToken("synthetic-token".into()));

    let answered = pickle
        .answer_chat_request(
            "req-42",
            &openpickle_api::ChatRequestAnswer::option("opt_1"),
        )
        .await
        .unwrap();
    assert_eq!(answered["status"], "ok");

    let live = pickle.get_chat_request_live_view("req-42").await.unwrap();
    assert_eq!(live["url"], "https://live.example/req-42");

    let requests = server.take();
    assert_eq!(requests.len(), 2);
    let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(
        body,
        serde_json::json!({
            "action": "select",
            "in_call": false,
            "option_id": "opt_1",
        })
    );
}

#[tokio::test]
async fn resolve_backend_endpoints_parses_released_build_and_api_url() {
    let server = MockServer::start(|request| {
        assert_eq!(request.path, "/api/backend-endpoints");
        assert_eq!(request.header("authorization"), None);
        Reply::json(
            200,
            r#"{"ttl_s":300,"released_build":"202612041000","character_api":"https://character-api-prod.picklemem.com"}"#,
        )
    })
    .await;
    let url = format!("{}/api/backend-endpoints", server.url());
    let endpoints = openpickle_api::resolve_backend_endpoints(Some(&url))
        .await
        .unwrap();
    assert_eq!(endpoints.ttl_s, Some(300));
    assert_eq!(endpoints.released_build.as_deref(), Some("202612041000"));
    assert_eq!(
        endpoints.character_api.as_deref(),
        Some("https://character-api-prod.picklemem.com")
    );
}

#[test]
fn api_error_classifiers_identify_suspension_kakao_collision_and_cdn_block() {
    let suspended = openpickle_api::ApiError {
        method: Method::GET,
        path: "/api/sync".into(),
        status: 403,
        detail: Some("account_suspended".into()),
        body: br#"{"detail":"account_suspended"}"#.as_slice().into(),
    };
    assert!(suspended.is_account_suspended());
    assert!(!suspended.is_cdn_forbidden());

    let kakao_taken = openpickle_api::ApiError {
        method: Method::POST,
        path: "/api/login-sessions/phone-code".into(),
        status: 409,
        detail: Some("phone_taken".into()),
        body: br#"{"detail":"phone_taken","method":"kakao"}"#.as_slice().into(),
    };
    assert!(kakao_taken.is_phone_taken_kakao());

    let cdn_block = openpickle_api::ApiError {
        method: Method::GET,
        path: "/api/sync".into(),
        status: 403,
        detail: None,
        body: b"<!DOCTYPE html><html><title>ERROR: CloudFront</title></html>"
            .as_slice()
            .into(),
    };
    assert!(cdn_block.is_cdn_forbidden());
    assert!(!cdn_block.is_account_suspended());
}

#[test]
fn client_profile_from_lookup_overrides_build_and_user_agent() {
    let profile = openpickle_api::ClientProfile::from_lookup(|key| match key {
        "PICKLE_APP_VERSION" => Some("1.2.0".into()),
        "PICKLE_APP_BUILD" => Some("202612050001".into()),
        "PICKLE_STOREFRONT" => Some("".into()),
        _ => None,
    });
    assert_eq!(profile.app_version, "1.2.0");
    assert_eq!(profile.app_build, "202612050001");
    assert!(profile.user_agent.starts_with("Pickle/202612050001 "));
    assert_eq!(profile.storefront_country, None);
}

#[tokio::test]
async fn stytch_oauth_exchange_and_stytch_session_issue_pickle_session() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/sdk/v1/oauth/authenticate" => Reply::json(
            200,
            r#"{"status_code":200,"data":{"session_jwt":"stytch-jwt-fixture","session_token":"stytch-tok"}}"#,
        ),
        "/api/login-sessions" => Reply::json(
            200,
            r#"{"status":"issued","user_id":"user-apple-1","login_session_token":"ls_apple_1","login_session_jwt":"pickle-jwt-1","expires_at":"2030-01-01T00:00:00Z"}"#,
        ),
        _ => Reply::json(404, r#"{"detail":"not_found"}"#),
    })
    .await;

    let stytch = openpickle_api::stytch::StytchConfig {
        authenticate_url: format!("{}/sdk/v1/oauth/authenticate", server.url()),
        ..Default::default()
    };
    let pickle = client(&server, Credentials::default());
    let auth = pickle
        .request_stytch_authorize_url(&stytch, openpickle_api::stytch::StytchOAuthProvider::Apple)
        .unwrap();
    let session_jwt = pickle
        .exchange_stytch_token(&stytch, "oauth-callback-token", &auth.verifier)
        .await
        .unwrap();
    assert_eq!(session_jwt, "stytch-jwt-fixture");

    let outcome = pickle
        .login_with_stytch_session(&session_jwt)
        .await
        .unwrap();
    let openpickle_api::SocialLoginOutcome::Issued(issued) = outcome else {
        panic!("expected issued Pickle session from stytch_session");
    };
    assert_eq!(issued.user_id, "user-apple-1");
    assert_eq!(issued.login_session_token, "ls_apple_1");

    let calls = server.take();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].path, "/sdk/v1/oauth/authenticate");
    assert!(
        calls[0]
            .header("authorization")
            .unwrap()
            .starts_with("Basic ")
    );
    assert!(calls[0].header("x-sdk-client").is_some());
    let auth_body: serde_json::Value = serde_json::from_slice(&calls[0].body).unwrap();
    assert_eq!(auth_body["token"], "oauth-callback-token");
    assert_eq!(auth_body["code_verifier"], auth.verifier);

    assert_eq!(calls[1].path, "/api/login-sessions");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&calls[1].body).unwrap(),
        serde_json::json!({"kind":"stytch_session","session_jwt":"stytch-jwt-fixture"})
    );
}

#[tokio::test]
async fn stytch_passkey_flow_issues_pickle_session() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/sdk/v1/webauthn/authenticate/start/primary" => Reply::json(
            200,
            r#"{"status_code":200,"data":{"public_key_credential_request_options":"{\"allowCredentials\":[],\"challenge\":\"pk-chal-1\",\"rpId\":\"pickle.com\",\"timeout\":300000,\"userVerification\":\"discouraged\"}","user_id":""}}"#,
        ),
        "/sdk/v1/webauthn/authenticate" => Reply::json(
            200,
            r#"{"status_code":200,"data":{"session_jwt":"stytch-passkey-jwt","session_token":"stytch-pk-tok"}}"#,
        ),
        "/api/login-sessions" => Reply::json(
            200,
            r#"{"status":"issued","user_id":"user-apple-passkey","login_session_token":"ls_pk_1","login_session_jwt":"pickle-jwt-pk","expires_at":"2030-01-01T00:00:00Z"}"#,
        ),
        _ => Reply::json(404, r#"{"detail":"not_found"}"#),
    })
    .await;

    let stytch = openpickle_api::stytch::StytchConfig {
        webauthn_start_url: format!(
            "{}/sdk/v1/webauthn/authenticate/start/primary",
            server.url()
        ),
        webauthn_authenticate_url: format!("{}/sdk/v1/webauthn/authenticate", server.url()),
        ..Default::default()
    };
    let pickle = client(&server, Credentials::default());

    let challenge = pickle.start_stytch_passkey(&stytch).await.unwrap();
    assert_eq!(challenge.domain, "pickle.com");
    assert_eq!(challenge.origin, "https://pickle.com");
    assert!(challenge.request_options_json.contains("pk-chal-1"));

    let cred = r#"{"id":"cred-1","rawId":"cred-1","type":"public-key","response":{"clientDataJSON":"e30","authenticatorData":"AA","signature":"BB","userHandle":"CC"}}"#;
    let session_jwt = pickle
        .authenticate_stytch_passkey(&stytch, cred)
        .await
        .unwrap();
    assert_eq!(session_jwt, "stytch-passkey-jwt");

    let outcome = pickle
        .login_with_stytch_session(&session_jwt)
        .await
        .unwrap();
    let openpickle_api::SocialLoginOutcome::Issued(issued) = outcome else {
        panic!("expected issued Pickle session from passkey stytch_session");
    };
    assert_eq!(issued.user_id, "user-apple-passkey");
    assert_eq!(issued.login_session_token, "ls_pk_1");

    let calls = server.take();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].path, "/sdk/v1/webauthn/authenticate/start/primary");
    assert_eq!(calls[1].path, "/sdk/v1/webauthn/authenticate");
    assert_eq!(calls[2].path, "/api/login-sessions");
}

#[tokio::test]
async fn apple_id_token_flow_issues_pickle_session() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/sdk/v1/oauth/apple/id_token/authenticate" => Reply::json(
            200,
            r#"{"status_code":200,"data":{"session_jwt":"stytch-apple-jwt","session_token":"stytch-apple-tok"}}"#,
        ),
        "/api/login-sessions" => Reply::json(
            200,
            r#"{"status":"issued","user_id":"user-apple","login_session_token":"ls_apple_1","login_session_jwt":"pickle-jwt-apple","expires_at":"2030-01-01T00:00:00Z"}"#,
        ),
        _ => Reply::json(404, r#"{"detail":"not_found"}"#),
    })
    .await;

    let stytch = openpickle_api::stytch::StytchConfig {
        apple_id_token_authenticate_url: format!(
            "{}/sdk/v1/oauth/apple/id_token/authenticate",
            server.url()
        ),
        ..Default::default()
    };
    let pickle = client(&server, Credentials::default());

    let session_jwt = pickle
        .authenticate_stytch_apple_id_token(
            &stytch,
            "header.payload.signature",
            Some("raw-nonce-1"),
        )
        .await
        .unwrap();
    assert_eq!(session_jwt, "stytch-apple-jwt");

    let outcome = pickle
        .login_with_stytch_session(&session_jwt)
        .await
        .unwrap();
    let openpickle_api::SocialLoginOutcome::Issued(issued) = outcome else {
        panic!("expected an issued Pickle session from the Apple id_token flow");
    };
    assert_eq!(issued.user_id, "user-apple");

    let calls = server.take();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].path, "/sdk/v1/oauth/apple/id_token/authenticate");
    assert!(calls[0].header("authorization").is_some());
    let body: serde_json::Value = serde_json::from_slice(&calls[0].body).unwrap();
    assert_eq!(body["id_token"], "header.payload.signature");
    assert_eq!(body["nonce"], "raw-nonce-1");
    assert_eq!(body["session_duration_minutes"], 60);
    let body: serde_json::Value = serde_json::from_slice(&calls[1].body).unwrap();
    assert_eq!(body["kind"], "stytch_session");
    assert_eq!(body["session_jwt"], "stytch-apple-jwt");
}

// ---- Pickle's own Passkey sign-in ----
//
// Pickle adds passkeys to its own backend, not to Stytch, so these endpoints are the contract
// above. Only a local mock server talks to them: the real backend refuses automated clients.

const PASSKEY_OPTIONS: &str = r#"{"challenge":"pickle-chal-1","rpId":"pickle.com","allowCredentials":[],"timeout":300000,"userVerification":"discouraged"}"#;

#[tokio::test]
async fn passkey_flow_issues_pickle_session() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/api/login-sessions/passkey-options" => Reply::json(
            200,
            format!(
                r#"{{"options":{}}}"#,
                serde_json::to_string(PASSKEY_OPTIONS).unwrap()
            ),
        ),
        "/api/login-sessions" => Reply::json(
            200,
            r#"{"status":"issued","user_id":"user-passkey","login_session_token":"ls_pk_pickle_1","login_session_jwt":"pickle-jwt-pk","expires_at":"2030-01-01T00:00:00Z"}"#,
        ),
        _ => Reply::json(404, r#"{"detail":"not_found"}"#),
    })
    .await;

    let pickle = client(&server, Credentials::default());

    let challenge = pickle.start_passkey_auth().await.unwrap();
    assert_eq!(challenge.domain, "pickle.com");
    assert_eq!(challenge.origin, "https://pickle.com");
    assert_eq!(challenge.challenge_id, None);
    assert!(challenge.request_options_json.contains("pickle-chal-1"));

    let cred = r#"{"id":"cred-1","rawId":"cred-1","type":"public-key","response":{"clientDataJSON":"e30","authenticatorData":"AA","signature":"BB","userHandle":"CC"}}"#;
    let outcome = pickle
        .login_with_passkey(cred, challenge.challenge_id.as_deref())
        .await
        .unwrap();
    let openpickle_api::SocialLoginOutcome::Issued(issued) = outcome else {
        panic!("expected an issued session from a Passkey sign-in");
    };
    assert_eq!(issued.user_id, "user-passkey");
    assert_eq!(issued.login_session_token, "ls_pk_pickle_1");

    let calls = server.take();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].method, "POST");
    assert_eq!(calls[0].path, "/api/login-sessions/passkey-options");
    // The app identity headers, exactly as `sign_in_options()` sets them; nothing added.
    assert_eq!(calls[0].header("x-pickle-sign-in-flow"), Some("2"));
    assert_eq!(calls[0].header("x-pickle-onboarding-flow"), Some("4"));
    assert_eq!(calls[0].header("x-client-platform"), Some("ios"));
    assert!(calls[0].header("authorization").is_none());
    // The live endpoint requires a JSON body; `{}` is what it accepts.
    assert_eq!(calls[0].header("content-type"), Some("application/json"));
    assert_eq!(calls[0].body, b"{}");

    assert_eq!(calls[1].path, "/api/login-sessions");
    assert_eq!(calls[1].header("x-pickle-sign-in-flow"), Some("2"));
    let body: serde_json::Value = serde_json::from_slice(&calls[1].body).unwrap();
    assert_eq!(body["kind"], "passkey");
    assert!(body.get("challenge_id").is_none());
    // Live-measured: the assertion goes under `assertion`; `credential` is refused with
    // 400 invalid_input at the schema gate.
    assert!(body.get("credential").is_none());
    assert_eq!(body["assertion"]["id"], "cred-1");
}

#[tokio::test]
async fn passkey_login_can_still_hit_the_phone_verification_wall() {
    let server = MockServer::start(|_| {
        Reply::json(
            200,
            r#"{"status":"phone_verification_required","identity_ticket":"fixture-ticket"}"#,
        )
    })
    .await;
    let pickle = client(&server, Credentials::default());

    let cred = r#"{"id":"cred-1","rawId":"cred-1","type":"public-key","response":{"authenticatorData":"AA","signature":"BB"}}"#;
    let outcome = pickle.login_with_passkey(cred, None).await.unwrap();

    // A phone wall is a normal branch of the same outcome, not an error.
    let openpickle_api::SocialLoginOutcome::PhoneVerificationRequired { identity_ticket } = outcome
    else {
        panic!("expected phone verification from a Passkey sign-in");
    };
    assert_eq!(identity_ticket, "fixture-ticket");

    let calls = server.take();
    assert_eq!(calls.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(&calls[0].body).unwrap();
    assert_eq!(body["kind"], "passkey");
    assert!(body.get("challenge_id").is_none());
}

#[tokio::test]
async fn passkey_options_for_another_relying_party_are_refused_before_signing() {
    let foreign = PASSKEY_OPTIONS.replace("pickle.com", "evil.example");
    let server = MockServer::start(move |_| {
        Reply::json(
            200,
            format!(
                r#"{{"public_key_credential_request_options":{}}}"#,
                serde_json::to_string(&foreign).unwrap()
            ),
        )
    })
    .await;
    let pickle = client(&server, Credentials::default());

    let error = pickle.start_passkey_auth().await.unwrap_err();
    assert!(
        matches!(
            error,
            Error::Passkey(openpickle_api::passkey::PasskeyError::WrongRelyingParty { .. })
        ),
        "expected a relying-party refusal, got {error}"
    );
    assert_eq!(server.take().len(), 1);
}

#[tokio::test]
async fn a_credential_that_is_not_one_never_reaches_the_server() {
    let server = MockServer::start(|_| Reply::json(500, "{}")).await;
    let pickle = client(&server, Credentials::default());

    for bad in ["", "not json", r#"{"id":"cred-1"}"#] {
        // `SocialLoginOutcome` has no `Debug`; match instead of `unwrap_err`.
        let error = match pickle.login_with_passkey(bad, None).await {
            Ok(_) => panic!("expected {bad:?} to be refused"),
            Err(error) => error,
        };
        assert!(
            matches!(
                error,
                Error::Passkey(openpickle_api::passkey::PasskeyError::InvalidCredential)
            ),
            "expected a credential refusal, got {error}"
        );
    }
    assert!(server.take().is_empty());
}

#[tokio::test]
async fn passkey_options_answered_with_a_refusal_are_not_retried() {
    let server = MockServer::start(|_| {
        Reply::json(
            403,
            r#"{"detail":"NOTICE TO AUTOMATED AGENTS AND THEIR OPERATORS"}"#,
        )
    })
    .await;
    let pickle = client(&server, Credentials::default());

    let error = pickle.start_passkey_auth().await.unwrap_err();
    let api = error.api().unwrap();
    assert_eq!(api.status, 403);
    // One request: a refusal is a refusal, never something to retry.
    assert_eq!(server.take().len(), 1);
}

struct FakeExternalStore {
    snapshot: Mutex<openpickle_api::SessionSnapshot>,
}

struct FakeExternalGuard {
    store: Arc<FakeExternalStore>,
}

impl openpickle_api::SessionLockGuard for FakeExternalGuard {
    fn reload(&self) -> std::io::Result<Option<openpickle_api::SessionSnapshot>> {
        Ok(Some(self.store.snapshot.lock().unwrap().clone()))
    }

    fn save_rotation(&self, refresh: &openpickle_api::LoginSessionRefresh) -> std::io::Result<()> {
        let mut snap = self.store.snapshot.lock().unwrap();
        snap.refresh_token = refresh.login_session_token.clone();
        snap.access_token = Some(refresh.login_session_jwt.clone());
        Ok(())
    }
}

#[tokio::test]
async fn external_locker_adopts_peer_rotated_jwt_without_calling_refresh() {
    let peer_jwt = jwt(3600);
    let expected_auth = format!("Bearer {peer_jwt}");
    let server = MockServer::start(move |request| match request.path.as_str() {
        "/api/sync" => {
            if request.header("authorization") == Some(expected_auth.as_str()) {
                Reply::json(200, SYNC)
            } else {
                Reply::json(401, r#"{"detail":"token_expired"}"#)
            }
        }
        "/api/login-sessions/refresh" => Reply::json(500, r#"{"detail":"should_not_refresh"}"#),
        _ => Reply::json(404, r#"{"detail":"not_found"}"#),
    })
    .await;

    let store = Arc::new(FakeExternalStore {
        snapshot: Mutex::new(openpickle_api::SessionSnapshot {
            refresh_token: "ls_peer_rotated".into(),
            access_token: Some(peer_jwt),
        }),
    });
    let locker_store = store.clone();
    let session = LoginSession::new("ls_old_local", |_| Ok(())).with_external_locker(move || {
        Ok(Box::new(FakeExternalGuard {
            store: locker_store.clone(),
        }))
    });
    let pickle = client(&server, Credentials::LoginSession(session));

    pickle.sync().await.unwrap();

    let calls = server.take();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].path, "/api/sync");
}

#[tokio::test]
async fn external_locker_skips_rejected_jwt_and_rotates_under_lock() {
    let rejected_jwt = jwt(3600);
    let fresh_jwt = jwt(7200);
    let expected_auth = format!("Bearer {fresh_jwt}");
    let refresh_reply = format!(
        r#"{{"login_session_token":"ls_rotated_2","login_session_jwt":"{fresh_jwt}","expires_at":"2030-01-01T00:00:00Z"}}"#
    );
    let server = MockServer::start(move |request| match request.path.as_str() {
        "/api/sync" => {
            if request.header("authorization") == Some(expected_auth.as_str()) {
                Reply::json(200, SYNC)
            } else {
                Reply::json(401, r#"{"detail":"token_expired"}"#)
            }
        }
        "/api/login-sessions/refresh" => Reply::json(200, refresh_reply.as_str()),
        _ => Reply::json(404, r#"{"detail":"not_found"}"#),
    })
    .await;

    let store = Arc::new(FakeExternalStore {
        snapshot: Mutex::new(openpickle_api::SessionSnapshot {
            refresh_token: "ls_initial_1".into(),
            access_token: Some(rejected_jwt.clone()),
        }),
    });
    let locker_store = store.clone();
    let session = LoginSession::new("ls_initial_1", |_| Ok(()))
        .with_access_token(rejected_jwt)
        .with_external_locker(move || {
            Ok(Box::new(FakeExternalGuard {
                store: locker_store.clone(),
            }))
        });
    let pickle = client(&server, Credentials::LoginSession(session));

    pickle.sync().await.unwrap();

    let snap = store.snapshot.lock().unwrap().clone();
    assert_eq!(snap.refresh_token, "ls_rotated_2");
    assert_eq!(snap.access_token.as_deref(), Some(fresh_jwt.as_str()));

    let calls = server.take();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].path, "/api/sync");
    assert_eq!(calls[1].path, "/api/login-sessions/refresh");
    assert_eq!(calls[2].path, "/api/sync");
}
