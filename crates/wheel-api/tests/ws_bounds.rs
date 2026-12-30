// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! What bounds an **established** WebSocket bridge — ADVERSARY 011.
//!
//! 011 is explicit that the handshake timeout bounds only the handshake: once a bridge exists it has
//! no idle timeout, no lifetime cap, and no per-project connection cap, and on the production
//! `process` backend one project holding many silent-but-established bridges is a *cross-tenant*
//! availability problem rather than a self-inflicted one.
//!
//! The controls are only worth claiming if they can be watched working, so these are real sockets
//! against the real router rather than unit tests of the counter. `http::bridges` has the unit
//! tests; this is the half that proves the counter is actually consulted, that the actor markers
//! reach the engine on a path that forwards no client headers at all, and that a revoked member's
//! socket is closed rather than left open until it happens to end.
//!
//! On **SQLite**, deliberately: `ws_bridge_db.rs` covers the same bridge on Postgres but skips
//! without `TEST_DATABASE_URL`, so it does not run on a laptop — and a control that only runs where
//! somebody remembered to set an environment variable is one nobody watches go red.

// Exercises the SQLite backend, so it exists only in a build that has one.
#![cfg(feature = "sqlite")]

use axum::extract::State;
use axum::http::HeaderMap;
use futures_util::StreamExt;
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wheel_api::config::{AuthMode, Config, Env, SignupPolicy};
use wheel_api::crypto::Secret;
use wheel_api::db::Db;
use wheel_api::orchestrator::{NoopOrchestrator, Orchestrator};
use wheel_api::state::{AppState, Inner};

/// Headers the engine saw on each accepted upgrade. The WS path builds a *fresh* request and
/// forwards no client header at all, so anything here got there because the API put it there.
#[derive(Clone, Default)]
struct UpgradeLog(Arc<Mutex<Vec<HeaderMap>>>);

/// An "engine" that accepts a websocket, records the handshake headers, and then stays silent —
/// which is exactly the shape of a legitimately idle events stream.
async fn mock_engine_ws() -> (String, UpgradeLog) {
    let log = UpgradeLog::default();
    let app = axum::Router::new()
        .route(
            "/v1/events",
            axum::routing::get(
                |State(log): State<UpgradeLog>,
                 headers: HeaderMap,
                 ws: axum::extract::ws::WebSocketUpgrade| async move {
                    log.0.lock().unwrap().push(headers);
                    ws.on_upgrade(|mut socket| async move {
                        // Echo, so a test can prove the bridge still relays while bounded.
                        while let Some(Ok(msg)) = socket.recv().await {
                            let msg = match msg {
                                axum::extract::ws::Message::Text(t) if t.as_str() == "flood" => {
                                    axum::extract::ws::Message::Text("z".repeat(FLOOD).into())
                                }
                                other => other,
                            };
                            if socket.send(msg).await.is_err() {
                                break;
                            }
                        }
                    })
                },
            ),
        )
        .with_state(log.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), log)
}

fn cfg(db_url: &str, engine: &str, max_bridges: usize, lifetime: u64) -> Config {
    let _ = engine;
    Config {
        env: Env::Prod,
        bind_addr: "127.0.0.1:0".into(),
        database_url: db_url.into(),
        jwks_url: "https://clerk.test/jwks".into(),
        jwks_issuer: "https://clerk.test".into(),
        jwks_azp: vec![],
        dev_secret: None,
        auth_mode: AuthMode::Local,
        session_secret: Secret::new("session-secret-that-is-at-least-32-chars"),
        signup: SignupPolicy::Open,
        external: None,
        master_key: [8u8; 32],
        host_url: "http://host.invalid".into(),
        host_secret: Secret::new("host-secret"),
        engine_port: 7000,
        engine_reads: wheel_api::config::EngineReads::DEFAULT,
        public_base_url: "https://api.wheel.test".into(),
        max_projects_per_user: 20,
        project_creates: wheel_api::config::CreateLimits::DEFAULT,
        ingress_rate_per_min: 10_000,
        ingress_body_limit_bytes: 5 * 1024 * 1024,
        proxy_timeout_secs: 30,
        host_connect_timeout_secs: 3,
        ws_max_bridges_per_project: max_bridges,
        ws_max_lifetime_secs: lifetime,
        operator_user_id: None,
        flags_env: Default::default(),
    }
}

struct Api {
    base: String,
    db: Db,
    membership: wheel_api::membership::MembershipEvents,
    engine: UpgradeLog,
}

async fn serve(max_bridges: usize, lifetime: u64) -> Api {
    serve_with(
        max_bridges,
        lifetime,
        wheel_api::config::EngineReads::DEFAULT,
    )
    .await
}

/// What the mock engine answers to "flood": past the ceiling the size tests set, under the default.
const FLOOD: usize = 4096;

async fn serve_with(
    max_bridges: usize,
    lifetime: u64,
    reads: wheel_api::config::EngineReads,
) -> Api {
    let (engine_base, engine) = mock_engine_ws().await;
    let path = std::env::temp_dir().join(format!("wheel-wsb-{}.db", uuid::Uuid::new_v4()));
    let url = format!("sqlite://{}", path.display());
    let db = Db::connect(&url).await.expect("connect and migrate");
    let membership = wheel_api::membership::MembershipEvents::new();

    let mut cfg = cfg(&url, &engine_base, max_bridges, lifetime);
    cfg.engine_reads = reads;
    let state = AppState::new(Inner {
        jwks: wheel_api::auth::jwks::JwksCache::new(
            "https://clerk.test/jwks".into(),
            reqwest::Client::new(),
        ),
        cfg,
        db: db.clone(),
        http: reqwest::Client::new(),
        orch: Arc::new(NoopOrchestrator) as Arc<dyn Orchestrator>,
        ingress_limiter: wheel_api::http::ratelimit::RateLimiter::new(10_000),
        auth_limiter: wheel_api::http::authlimit::AuthLimiter::new(10_000, 10_000),
        mcp_reads: tokio::sync::Semaphore::new(
            wheel_api::config::EngineReads::DEFAULT.mcp_max_in_flight,
        ),
        engine_base_override: Some(engine_base),
        membership: membership.clone(),
        external_jwks: None,
        bridges: wheel_api::http::bridges::BridgeCounter::new(),
    });

    let app = wheel_api::build_router(state, &[]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Api {
        base: format!("http://{addr}"),
        db,
        membership,
        engine,
    }
}

async fn post(
    base: &str,
    path: &str,
    token: Option<&str>,
    body: Option<serde_json::Value>,
) -> (reqwest::StatusCode, serde_json::Value) {
    let c = reqwest::Client::new();
    let mut req = c.post(format!("{base}{path}"));
    if let Some(t) = token {
        req = req.header("x-auth-token", t);
    }
    if let Some(b) = body {
        req = req.json(&b);
    }
    let res = req.send().await.unwrap();
    let status = res.status();
    (status, res.json().await.unwrap_or(serde_json::Value::Null))
}

async fn signup(base: &str, email: &str) -> (String, String) {
    let (status, body) = post(
        base,
        "/v1/auth/signup",
        None,
        Some(json!({"email": email, "password": "Correct-Horse-9!"})),
    )
    .await;
    assert_eq!(status, 201, "signup failed: {body}");
    let token = body["token"].as_str().unwrap().to_string();
    let c = reqwest::Client::new();
    let me: serde_json::Value = c
        .get(format!("{base}/v1/auth/me"))
        .header("x-auth-token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    (token, me["id"].as_str().unwrap().to_string())
}

async fn project(base: &str, token: &str) -> String {
    let (status, body) = post(
        base,
        "/v1/projects",
        Some(token),
        Some(json!({"name": "ws"})),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    body["id"].as_str().unwrap().to_string()
}

async fn ticket(base: &str, token: &str, pid: &str) -> String {
    let (status, body) = post(
        base,
        &format!("/v1/projects/{pid}/ws-ticket"),
        Some(token),
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    body["ticket"].as_str().unwrap().to_string()
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn open(base: &str, token: &str, pid: &str) -> Result<Socket, String> {
    let t = ticket(base, token, pid).await;
    let url = format!(
        "{}/v1/projects/{pid}/engine/v1/events?ticket={t}",
        base.replace("http://", "ws://")
    );
    match tokio_tungstenite::connect_async(&url).await {
        Ok((s, _)) => Ok(s),
        Err(e) => Err(e.to_string()),
    }
}

/// **The cross-tenant control.** 011 calls the per-project cap the highest-priority of its three
/// recommendations, because it bounds the blast radius whatever the idle story turns out to be.
#[tokio::test]
async fn a_project_cannot_hold_more_bridges_than_its_cap() {
    let api = serve(2, 3600).await;
    let (token, _) = signup(&api.base, "cap@example.com").await;
    let pid = project(&api.base, &token).await;

    let _a = open(&api.base, &token, &pid).await.expect("first bridge");
    let _b = open(&api.base, &token, &pid).await.expect("second bridge");

    let refused = open(&api.base, &token, &pid)
        .await
        .expect_err("the third bridge must be refused");
    assert!(
        refused.contains("503"),
        "the cap should answer 503 — a concurrency ceiling, not a rate and not a bad gateway: {refused}"
    );

    // A closed bridge frees its slot: the counter releases on drop, so every way a socket can end
    // returns the slot rather than only the tidy one.
    drop(_a);
    // Give the server side a moment to observe the close.
    for _ in 0..50 {
        if open(&api.base, &token, &pid).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("a slot was never released after a bridge closed");
}

/// One project's bridges must not consume another's budget — otherwise the cap is a global limit
/// wearing a per-project label, and one tenant starves the rest.
#[tokio::test]
async fn one_projects_bridges_do_not_consume_anothers_budget() {
    let api = serve(1, 3600).await;
    let (token, _) = signup(&api.base, "two@example.com").await;
    let a = project(&api.base, &token).await;
    let b = project(&api.base, &token).await;

    let _first = open(&api.base, &token, &a).await.expect("project a");
    assert!(
        open(&api.base, &token, &a).await.is_err(),
        "a is at its cap"
    );
    let _other = open(&api.base, &token, &b)
        .await
        .expect("project b has its own budget");
}

/// The WS path builds a fresh request and forwards no client header, so the actor markers exist
/// upstream only because this path adds them explicitly. Assuming the HTTP path's behaviour covers
/// it is the mistake available at that line.
#[tokio::test]
async fn the_websocket_handshake_carries_the_actor_markers() {
    let api = serve(4, 3600).await;
    let (token, user_id) = signup(&api.base, "actor@example.com").await;
    let pid = project(&api.base, &token).await;
    let _s = open(&api.base, &token, &pid).await.expect("a bridge");

    let seen = api.engine.0.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "the engine saw {} upgrades", seen.len());
    let h = &seen[0];
    assert_eq!(
        h.get("x-wheel-actor-id").unwrap().to_str().unwrap(),
        user_id,
        "the upgrade reached the engine unattributed"
    );
    assert_eq!(h.get("x-wheel-actor-tier").unwrap(), "admin");
    // The ticket branch produces its own credential name, so the engine can tell how the socket was
    // opened — a ticket is not a session.
    assert_eq!(h.get("x-wheel-actor-credential").unwrap(), "ws_ticket");
    // The ticket has been consumed and must not travel further down the chain.
    assert!(h.get("x-auth-token").is_none());
}

/// A revoked member's socket closes, rather than surviving until it happens to end. On SQLite the
/// notification is in-process; the periodic re-check is what makes this certain on either backend,
/// and this proves the fast path is wired at all.
#[tokio::test]
async fn revoking_a_member_closes_their_live_bridge() {
    let api = serve(4, 3600).await;
    let (owner, _) = signup(&api.base, "owner@example.com").await;
    let (guest, guest_id) = signup(&api.base, "guest@example.com").await;
    let pid = project(&api.base, &owner).await;

    let (status, body) = post(
        &api.base,
        &format!("/v1/projects/{pid}/members"),
        Some(&owner),
        Some(json!({"user_id": guest_id, "role": "guest"})),
    )
    .await;
    assert_eq!(status, 201, "{body}");

    let mut socket = open(&api.base, &guest, &pid)
        .await
        .expect("the guest's bridge");

    let c = reqwest::Client::new();
    let res = c
        .delete(format!("{}/v1/projects/{pid}/members/{guest_id}", api.base))
        .header("x-auth-token", &owner)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 204);

    // The socket must end. Reading returns `None` (clean close) or an error; either is closure, and
    // asserting on *which* would be asserting on tungstenite rather than on us.
    let closed = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match socket.next().await {
                None => return true,
                Some(Err(_)) => return true,
                Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) => return true,
                Some(Ok(_)) => continue,
            }
        }
    })
    .await;
    assert!(
        matches!(closed, Ok(true)),
        "a revoked member's bridge stayed open"
    );
}

/// The absolute cap. Set to one second here; in production it is an hour, and it is the thing that
/// bounds how long a missed revocation can persist even if the notification and the re-check both
/// fail.
#[tokio::test]
async fn a_bridge_does_not_outlive_its_lifetime_cap() {
    let api = serve(4, 1).await;
    let (token, _) = signup(&api.base, "life@example.com").await;
    let pid = project(&api.base, &token).await;
    let mut socket = open(&api.base, &token, &pid).await.expect("a bridge");

    let closed = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match socket.next().await {
                None | Some(Err(_)) => return true,
                Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) => return true,
                Some(Ok(_)) => continue,
            }
        }
    })
    .await;
    assert!(matches!(closed, Ok(true)), "a bridge outlived its cap");

    // And the slot came back, so a client that reconnects after the cap is not locked out.
    let _ = &api.db;
    let _ = &api.membership;
    assert!(
        open(&api.base, &token, &pid).await.is_ok(),
        "the capped bridge did not release its slot"
    );
}

// ---------------------------------------------------------------- disabled external identities

fn identity_cfg() -> wheel_api::config::ExternalAuth {
    wheel_api::config::ExternalAuth {
        provider: "test".into(),
        issuer: "https://idp.example".into(),
        audiences: vec!["wheel-test".into()],
        sole_audience: false,
        allow_issuer_audience: false,
        subject_claim: "sub".into(),
        azp: vec![],
        max_ttl_secs: None,
        token_header: None,
        provision: wheel_api::config::Provision::Auto,
        verifier: wheel_api::config::ExternalVerifier::ProxyHeader {
            subject_header: "x-forwarded-user".into(),
            email_header: None,
        },
    }
}

/// Link an external subject to an existing Wheel account, returning the identity's id.
async fn link(api: &Api, user_id: &str, subject: &str) -> uuid::Uuid {
    let verified = wheel_api::auth::external::Verified {
        subject: subject.into(),
        email: None,
    };
    wheel_api::auth::external::link(
        &api.db,
        &identity_cfg(),
        &verified,
        uuid::Uuid::parse_str(user_id).unwrap(),
    )
    .await
    .expect("link")
    .id
}

async fn closes(socket: &mut Socket, secs: u64) -> bool {
    matches!(
        tokio::time::timeout(Duration::from_secs(secs), async {
            loop {
                match socket.next().await {
                    None | Some(Err(_)) => return true,
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) => return true,
                    Some(Ok(_)) => continue,
                }
            }
        })
        .await,
        Ok(true)
    )
}

/// The mock engine echoes, so a frame coming back proves the bridge is still open end to end.
async fn still_relays(socket: &mut Socket) -> bool {
    use futures_util::SinkExt;
    if socket
        .send(tokio_tungstenite::tungstenite::Message::Text("ping".into()))
        .await
        .is_err()
    {
        return false;
    }
    matches!(
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match socket.next().await {
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Text(t))) if t == "ping" => {
                        return true
                    }
                    Some(Ok(_)) => continue,
                    _ => return false,
                }
            }
        })
        .await,
        Ok(true)
    )
}

/// Required change 5 on #136. Disabling an identity used to refuse the next HTTP request and leave
/// every open events stream running until its lifetime cap, because membership is unchanged by it
/// and the bridge only re-checked membership.
#[tokio::test]
async fn disabling_an_external_identity_closes_its_live_bridge_at_once() {
    let api = serve(4, 3600).await;
    let (token, user_id) = signup(&api.base, "ext@example.com").await;
    let pid = project(&api.base, &token).await;
    let identity = link(&api, &user_id, "alice").await;

    let mut socket = open(&api.base, &token, &pid).await.expect("a bridge");
    assert!(
        still_relays(&mut socket).await,
        "positive control: the bridge did not relay before the identity was disabled"
    );

    let disabled =
        wheel_api::auth::external::disable_and_announce(&api.db, &api.membership, &identity)
            .await
            .unwrap();
    assert!(disabled);
    assert!(
        closes(&mut socket, 10).await,
        "the live bridge of a disabled external identity stayed open"
    );
}

/// The announcement is the fast path; the re-check is what makes it certain. Disable WITHOUT
/// announcing (a lost NOTIFY, a row changed by hand), then send only the unrelated event that makes
/// the watcher look again — the bridge must still end, because the re-check reads the identity.
#[tokio::test]
async fn a_disabled_identity_is_caught_by_the_recheck_even_if_the_announcement_is_lost() {
    let api = serve(4, 3600).await;
    let (token, user_id) = signup(&api.base, "lost@example.com").await;
    let pid = project(&api.base, &token).await;
    let identity = link(&api, &user_id, "bob").await;

    let mut socket = open(&api.base, &token, &pid).await.expect("a bridge");
    assert!(still_relays(&mut socket).await);

    assert!(wheel_api::auth::external::disable(&api.db, &identity)
        .await
        .unwrap());
    // Nothing has told the bridge yet.
    assert!(
        still_relays(&mut socket).await,
        "the bridge closed before anything asked it to re-check, so this proves nothing"
    );
    api.membership
        .publish(wheel_api::membership::AccessChanged {
            project_id: uuid::Uuid::parse_str(&pid).unwrap(),
            user_id: user_id.clone(),
        });
    assert!(
        closes(&mut socket, 10).await,
        "a re-check did not notice the disabled identity"
    );
}

/// An account linked to two subjects is not cut off by disabling one: the socket does not say which
/// identity opened it, so closing on the first disabled one would end a person the operator has
/// not ended. The control for the rule "all identities disabled", not "any".
#[tokio::test]
async fn disabling_one_of_two_identities_leaves_the_bridge_open() {
    let api = serve(4, 3600).await;
    let (token, user_id) = signup(&api.base, "two-ids@example.com").await;
    let pid = project(&api.base, &token).await;
    let first = link(&api, &user_id, "carol-work").await;
    let second = link(&api, &user_id, "carol-home").await;

    let mut socket = open(&api.base, &token, &pid).await.expect("a bridge");
    assert!(
        wheel_api::auth::external::disable_and_announce(&api.db, &api.membership, &first)
            .await
            .unwrap()
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        still_relays(&mut socket).await,
        "disabling one of two identities closed a bridge whose owner still has a live one"
    );

    assert!(
        wheel_api::auth::external::disable_and_announce(&api.db, &api.membership, &second)
            .await
            .unwrap()
    );
    assert!(
        closes(&mut socket, 10).await,
        "with every identity disabled the bridge stayed open"
    );
}

fn small_ws_messages() -> wheel_api::config::EngineReads {
    wheel_api::config::EngineReads {
        ws_message_max_bytes: 1024,
        ..wheel_api::config::EngineReads::DEFAULT
    }
}

/// The engine end of the bridge is agent-controlled. A message over the ceiling closes the bridge
/// with 1009 (message too big) and a reason, rather than being buffered on a shared replica.
#[tokio::test]
async fn an_engine_message_over_the_ceiling_closes_the_bridge_with_1009() {
    use futures_util::SinkExt;
    let api = serve_with(4, 3600, small_ws_messages()).await;
    let (token, _) = signup(&api.base, "flood@example.com").await;
    let pid = project(&api.base, &token).await;
    let mut socket = open(&api.base, &token, &pid).await.expect("bridge");
    assert!(still_relays(&mut socket).await, "small messages still pass");

    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            "flood".into(),
        ))
        .await
        .unwrap();
    let close = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match socket.next().await {
                Some(Ok(tokio_tungstenite::tungstenite::Message::Close(frame))) => return frame,
                Some(Ok(tokio_tungstenite::tungstenite::Message::Text(t))) => {
                    panic!("an over-ceiling message was relayed ({} bytes)", t.len())
                }
                Some(Ok(_)) => continue,
                other => panic!("the bridge ended without a close frame: {other:?}"),
            }
        }
    })
    .await
    .expect("the bridge closes");
    let frame = close.expect("a close frame with a reason");
    assert_eq!(u16::from(frame.code), 1009);
    assert!(frame.reason.contains("size cap"), "{}", frame.reason);
}

/// The default ceiling relays the same message: the cap is what closed it, not the message.
#[tokio::test]
async fn the_same_engine_message_passes_under_the_default_ceiling() {
    use futures_util::SinkExt;
    let api = serve(4, 3600).await;
    let (token, _) = signup(&api.base, "noflood@example.com").await;
    let pid = project(&api.base, &token).await;
    let mut socket = open(&api.base, &token, &pid).await.expect("bridge");
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            "flood".into(),
        ))
        .await
        .unwrap();
    let got = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(Ok(tokio_tungstenite::tungstenite::Message::Text(t))) = socket.next().await
            {
                return t.len();
            }
        }
    })
    .await
    .expect("relayed");
    assert_eq!(got, FLOOD);
}

/// The client end is bounded the same way.
#[tokio::test]
async fn a_client_message_over_the_ceiling_ends_the_bridge() {
    use futures_util::SinkExt;
    let api = serve_with(4, 3600, small_ws_messages()).await;
    let (token, _) = signup(&api.base, "loud@example.com").await;
    let pid = project(&api.base, &token).await;
    let mut socket = open(&api.base, &token, &pid).await.expect("bridge");
    let _ = socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            "q".repeat(FLOOD).into(),
        ))
        .await;
    assert!(
        closes(&mut socket, 5).await,
        "an oversized client message must end the bridge"
    );
}
