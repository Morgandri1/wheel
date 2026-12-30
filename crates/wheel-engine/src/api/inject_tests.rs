// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Task 31 at the routes: who can set a vault wire's mode, and what each mode
//! lets a node's token read.

use axum::http::StatusCode;
use serde_json::{json, Value};
use tower::ServiceExt;
use uuid::Uuid;
use wheel_board::{
    AgentConfig, Event, Node, NodeConfig, Position, ScriptConfig, ScriptLanguage, VaultConfig,
    WireType,
};
use wheel_core::derived::SecretError;

use super::AppState;
use crate::db::board;

fn mk(state: &AppState, name: &str, config: NodeConfig) -> Uuid {
    let node = Node::new(
        Uuid::new_v4(),
        name.parse().unwrap(),
        Position::default(),
        config,
    );
    board::create(&state.db.lock().unwrap(), &node).unwrap();
    node.id
}

fn agent(state: &AppState) -> Uuid {
    mk(state, "worker", NodeConfig::Agent(AgentConfig::default()))
}

fn vault(state: &AppState, name: &str, keys: &[&str]) -> Uuid {
    let id = mk(state, name, NodeConfig::Vault(VaultConfig { keys: vec![] }));
    let conn = state.db.lock().unwrap();
    let vk = state.supervisor.vault_key().unwrap();
    for key in keys {
        crate::vault::put(&conn, vk, id, key, "the-value").unwrap();
    }
    id
}

async fn call(
    state: &AppState,
    method: &str,
    uri: &str,
    bearer: &str,
    body: Value,
) -> (StatusCode, Value) {
    let request = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {bearer}"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    let response = crate::api::router(state.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn operator(state: &AppState, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    let secret = state.cfg.engine_secret.clone();
    call(state, method, uri, &secret, body).await
}

fn token(state: &AppState, node: Uuid) -> String {
    crate::db::tokens::mint(&state.db.lock().unwrap(), node)
        .unwrap()
        .plaintext
}

/// The wire's selection: `None` is `read`.
fn mode(state: &AppState, from: Uuid, to: Uuid) -> Option<Vec<String>> {
    board::wires_from(&state.db.lock().unwrap(), from)
        .unwrap()
        .into_iter()
        .find(|w| w.to == to)
        .expect("the wire")
        .inject
        .map(|keys| keys.into_iter().map(|k| k.key).collect())
}

#[tokio::test]
async fn a_mode_is_set_at_create_and_changed_only_by_an_explicit_patch() {
    let state = crate::api::test_state();
    let (from, to) = (agent(&state), vault(&state, "creds", &["A", "B"]));
    let plain = json!({ "from": from, "to": to, "type": "read" });
    let with = |inject: Value| {
        let mut body = plain.clone();
        body["inject"] = inject;
        body
    };
    let only_a = Some(vec!["A".to_string()]);

    let (status, body) = operator(&state, "PATCH", "/v1/wires", with(Value::Null)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"]["code"], "wire_not_found", "{body}");

    let (status, body) = operator(&state, "POST", "/v1/wires", with(json!([{ "key": "A" }]))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(mode(&state, from, to), only_a);

    for inject in [json!([{ "key": "B" }]), Value::Null] {
        let (status, _) = operator(&state, "POST", "/v1/wires", with(inject.clone())).await;
        let refused = if inject.is_null() {
            StatusCode::OK
        } else {
            StatusCode::CONFLICT
        };
        assert_eq!(status, refused, "{inject}");
        assert_eq!(
            mode(&state, from, to),
            only_a,
            "a create never changes a mode"
        );
    }
    operator(&state, "POST", "/v1/wires", plain.clone()).await;
    operator(&state, "PATCH", "/v1/wires", plain.clone()).await;
    assert_eq!(mode(&state, from, to), only_a, "omission never widens");

    let (status, body) = operator(&state, "PATCH", "/v1/wires", with(Value::Null)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(mode(&state, from, to), None);
}

#[tokio::test]
async fn a_node_token_can_neither_change_a_mode_nor_name_one() {
    let state = crate::api::test_state();
    let (from, to) = (agent(&state), vault(&state, "creds", &["A"]));
    let wire = json!({ "from": from, "to": to, "type": "read", "inject": [{ "key": "A" }] });
    operator(&state, "POST", "/v1/wires", wire).await;
    let node = token(&state, from);

    let widen = json!({ "from": from, "to": to, "type": "read", "inject": null });
    let (status, _) = call(&state, "PATCH", "/v1/wires", &node, widen).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let mut events = state.events.subscribe();
    let smuggled = json!({ "addr": "creds", "value": "x", "inject": null });
    let (status, body) = call(&state, "POST", "/v1/cli/write", &node, smuggled).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let denial = loop {
        if let Event::WireDenied { denial } = events.try_recv().expect("a logged denial") {
            break denial;
        }
    };
    assert_eq!((denial.from, denial.target.as_str()), (from, "creds"));

    let (status, _) = call(
        &state,
        "POST",
        "/v1/cli/write",
        "not-a-token",
        json!({ "inject": [] }),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let unknown = json!({ "addr": "creds", "value": "x", "mode": "read" });
    let (status, body) = call(&state, "POST", "/v1/cli/write", &node, unknown).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(mode(&state, from, to), Some(vec!["A".to_string()]));
}

#[tokio::test]
async fn an_inject_wire_gives_no_value_and_lists_only_its_keys() {
    let script = NodeConfig::Script(ScriptConfig {
        language: ScriptLanguage::Python,
        source: "print(1)".into(),
        timeout_secs: None,
    });
    for holder in [NodeConfig::Agent(AgentConfig::default()), script] {
        let state = crate::api::test_state();
        let from = mk(&state, "holder", holder);
        let to = vault(&state, "store", &["PICKED", "OTHER"]);
        let wire =
            json!({ "from": from, "to": to, "type": "read", "inject": [{ "key": "PICKED" }] });
        operator(&state, "POST", "/v1/wires", wire.clone()).await;
        let node = token(&state, from);

        for key in ["PICKED", "OTHER", "ABSENT"] {
            let uri = format!("/v1/cli/secret?addr=store%2F{key}");
            let (status, body) = call(&state, "GET", &uri, &node, Value::Null).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{key}: {body}");
            assert_eq!(body["error"]["code"], "wire_denied", "{key}: {body}");
        }
        let list = "/v1/cli/secret/keys?node=store";
        let (_, body) = call(&state, "GET", list, &node, Value::Null).await;
        assert_eq!(body["keys"], json!(["PICKED"]));

        let mut read = wire;
        read["inject"] = Value::Null;
        operator(&state, "PATCH", "/v1/wires", read).await;
        let uri = "/v1/cli/secret?addr=store%2FOTHER";
        let (status, body) = call(&state, "GET", uri, &node, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["value"], "the-value");

        let narrow =
            json!({ "from": from, "to": to, "type": "read", "inject": [{ "key": "PICKED" }] });
        operator(&state, "PATCH", "/v1/wires", narrow).await;
        let (status, body) = call(&state, "GET", uri, &node, Value::Null).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "refused at once: {body}");
    }
}

#[tokio::test]
async fn a_put_that_a_reader_could_not_receive_is_refused_by_name() {
    let state = crate::api::test_state();
    let from = agent(&state);
    let renamed = vault(&state, "renamed", &["X"]);
    let read = vault(&state, "read", &[]);
    board::add_wire(&state.db.lock().unwrap(), from, read, WireType::Read, None).unwrap();
    let wire = json!({
        "from": from, "to": renamed, "type": "read",
        "inject": [{ "key": "X", "env": "SERVICE_TOKEN" }],
    });
    let (status, body) = operator(&state, "POST", "/v1/wires", wire).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let value = json!({ "value": "v" });
    for (key, status_code, code) in [
        ("LD_PRELOAD", StatusCode::BAD_REQUEST, "reserved_name"),
        (
            "SERVICE_TOKEN",
            StatusCode::CONFLICT,
            "ambiguous_credential",
        ),
    ] {
        let uri = format!("/v1/vault/{read}/{key}");
        let (status, body) = operator(&state, "PUT", &uri, value.clone()).await;
        assert_eq!(status, status_code, "{key}: {body}");
        assert_eq!(body["error"]["code"], code, "{key}: {body}");
    }

    // A key the inject wire does not select collides with nothing.
    let uri = format!("/v1/vault/{renamed}/DATABASE_URL");
    operator(
        &state,
        "PUT",
        &format!("/v1/vault/{read}/DATABASE_URL"),
        value.clone(),
    )
    .await;
    let (status, body) = operator(&state, "PUT", &uri, value).await;
    assert!(status.is_success(), "{status}: {body}");
}

#[tokio::test]
async fn a_refused_selection_is_a_denied_wire_that_names_the_reason() {
    let state = crate::api::test_state();
    let (from, to) = (agent(&state), vault(&state, "creds", &["A"]));
    let wire = json!({
        "from": from, "to": to, "type": "read",
        "inject": [{ "key": "A", "env": "LD_PRELOAD" }],
    });
    let (status, body) = operator(&state, "POST", "/v1/wires", wire).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "wire_denied", "{body}");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.contains("LD_PRELOAD"), "{message}");
    assert!(board::wires_from(&state.db.lock().unwrap(), from)
        .unwrap()
        .is_empty());
}

/// A state whose agents really start, on the fake harness.
fn running_state() -> AppState {
    let script = std::env::temp_dir().join(format!("wheel-inject-fake-{}.json", Uuid::new_v4()));
    std::fs::write(&script, "{}").unwrap();
    crate::api::test_state_with(
        crate::config::HarnessAuthPolicy::default(),
        Some(std::sync::Arc::new(crate::harness::fake::FakeClaude {
            config: script,
        })),
        |_| {},
    )
}

fn parked(state: &AppState, agent: Uuid) -> bool {
    let conn = state.db.lock().unwrap();
    board::agent_state(&conn, agent).unwrap().status == wheel_board::AgentStatus::Parked
}

/// The operator's store writes the same vault the routes do, so an agent in a
/// turn is marked and then parked.
#[tokio::test]
async fn a_secret_store_write_marks_a_busy_agent_and_parks_it_after_its_turn() {
    let state = running_state();
    let worker = agent(&state);
    let store = vault(&state, "store", &["TOKEN"]);
    let wire = json!({ "from": worker, "to": store, "type": "read" });
    operator(&state, "POST", "/v1/wires", wire).await;
    let secrets = state.components.secrets.for_operator(store).unwrap();
    let start = format!("/v1/agents/{worker}/start");
    operator(&state, "POST", &start, json!({})).await;

    let busy = || async {
        let turn = json!({ "body": "<<FAKE:SLEEP=3>>" });
        let uri = format!("/v1/agents/{worker}/send");
        operator(&state, "POST", &uri, turn).await;
        until(&state, worker, |s| {
            s.status == wheel_board::AgentStatus::Running
        })
        .await;
    };
    let marked_then_parked = || async {
        let during = board::agent_state(&state.db.lock().unwrap(), worker).unwrap();
        assert!(during.env_pending, "shown until the park");
        assert_eq!(during.status, wheel_board::AgentStatus::Running);
        until(&state, worker, |s| {
            s.status == wheel_board::AgentStatus::Parked
        })
        .await;
    };

    busy().await;
    secrets.put("TOKEN", "rotated").await.unwrap();
    marked_then_parked().await;

    busy().await;
    assert!(secrets.delete("TOKEN").await.unwrap());
    marked_then_parked().await;
}

/// No wire lets a node write a vault: a node's store refuses before anything changes.
#[tokio::test]
async fn a_node_cannot_write_a_vault_through_its_secret_store() {
    let state = running_state();
    let worker = agent(&state);
    let store = vault(&state, "store", &["TOKEN"]);
    let unwired = state.components.secrets.get(store, worker).unwrap();
    let wire = json!({ "from": worker, "to": store, "type": "read" });
    let refused = |e: SecretError| matches!(e, SecretError::ContextForbidden { .. });

    assert!(refused(unwired.put("TOKEN", "taken").await.unwrap_err()));
    operator(&state, "POST", "/v1/wires", wire).await;
    let reader = state.components.secrets.get(store, worker).unwrap();
    assert!(refused(reader.put("NEW", "taken").await.unwrap_err()));
    assert!(refused(reader.delete("TOKEN").await.unwrap_err()));

    let conn = state.db.lock().unwrap();
    let vk = state.supervisor.vault_key().unwrap();
    assert_eq!(crate::vault::list_keys(&conn, store).unwrap(), ["TOKEN"]);
    let value = crate::vault::get(&conn, vk, store, "TOKEN").unwrap();
    assert_eq!(value.as_deref(), Some("the-value"));
}

#[tokio::test]
async fn a_secret_store_write_that_would_be_ambiguous_is_refused_as_the_route_refuses_it() {
    let state = running_state();
    let worker = agent(&state);
    let held = vault(&state, "held", &["TOKEN"]);
    let other = vault(&state, "other", &[]);
    for to in [held, other] {
        let wire = json!({ "from": worker, "to": to, "type": "read" });
        operator(&state, "POST", "/v1/wires", wire).await;
    }

    let secrets = state.components.secrets.for_operator(other).unwrap();
    let why = secrets
        .put("TOKEN", "second")
        .await
        .unwrap_err()
        .to_string();
    assert!(why.contains("409 ambiguous_credential"), "{why}");
    assert!(why.contains("held") && why.contains("other"), "{why}");
    let conn = state.db.lock().unwrap();
    assert!(crate::vault::list_keys(&conn, other).unwrap().is_empty());
}

async fn until(state: &AppState, agent: Uuid, done: impl Fn(&wheel_board::AgentState) -> bool) {
    for _ in 0..200 {
        if done(&board::agent_state(&state.db.lock().unwrap(), agent).unwrap()) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("the agent never got there");
}

/// Every operator route that can change what a running agent's vaults give it
/// parks that agent; a write that changes nothing does not.
#[tokio::test]
async fn each_change_to_a_running_agents_vault_environment_parks_it() {
    let state = running_state();
    let holder = mk(&state, "holder", NodeConfig::Agent(AgentConfig::default()));
    let worker = agent(&state);
    let store = vault(&state, "store", &["TOKEN", "OTHER"]);
    let read = |from: Uuid| json!({ "from": from, "to": store, "type": "read" });
    let grant = || {
        let conn = state.db.lock().unwrap();
        board::add_wire(&conn, worker, store, WireType::Read, Some(holder)).unwrap();
    };
    let running = || async {
        state.supervisor.start(worker).await.unwrap();
        assert!(!parked(&state, worker));
    };
    let change = |method: &'static str, uri: String, body: Value| {
        let state = &state;
        async move {
            let (status, reply) = operator(state, method, &uri, body).await;
            assert!(status.is_success(), "{method} {uri}: {status} {reply}");
        }
    };
    let token = format!("/v1/vault/{store}/TOKEN");

    operator(&state, "POST", "/v1/wires", read(holder)).await;
    grant();
    running().await;
    change("PUT", token.clone(), json!({ "value": "the-value" })).await;
    assert!(!parked(&state, worker), "the same value changes nothing");
    change("PUT", token.clone(), json!({ "value": "rotated" })).await;
    assert!(parked(&state, worker), "a rotated value");

    running().await;
    change("DELETE", token, Value::Null).await;
    assert!(parked(&state, worker), "a deleted key");

    running().await;
    let mut narrowed = read(holder);
    narrowed["inject"] = json!([]);
    change("PATCH", "/v1/wires".into(), narrowed).await;
    assert!(parked(&state, worker), "a grant clamped with its grantor");

    let mut widened = read(holder);
    widened["inject"] = Value::Null;
    change("PATCH", "/v1/wires".into(), widened.clone()).await;
    operator(&state, "DELETE", "/v1/wires", read(worker)).await;
    grant();
    running().await;
    change("DELETE", format!("/v1/nodes/{holder}"), Value::Null).await;
    assert!(parked(&state, worker), "a deleted grantor");

    change("POST", "/v1/wires".into(), read(worker)).await;
    running().await;
    change("DELETE", "/v1/wires".into(), read(worker)).await;
    assert!(parked(&state, worker), "a removed wire");
    state.supervisor.shutdown().await;
}

#[tokio::test]
async fn a_skipped_entry_names_the_vault_key_and_never_its_value() {
    let state = running_state();
    let worker = agent(&state);
    // Stored while nothing read it; the board refuses the wire, so write the
    // row an older engine would have left.
    let store = vault(&state, "store", &["LD_LIBRARY_PATH"]);
    state
        .db
        .lock()
        .unwrap()
        .execute(
            "INSERT INTO wires (from_id, to_id, type, created_at) VALUES (?1, ?2, 'read', 0)",
            [worker.to_string(), store.to_string()],
        )
        .unwrap();
    state.supervisor.start(worker).await.unwrap();

    let (status, board) = operator(&state, "GET", "/v1/board", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{board}");
    let listed = board["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["name"] == "worker")
        .unwrap()["state"]["skipped_env"]
        .clone();
    assert_eq!(
        listed,
        json!([{ "vault": "store", "key": "LD_LIBRARY_PATH", "reason": "reserved" }])
    );
    assert!(!board.to_string().contains("the-value"), "{board}");
    state.supervisor.shutdown().await;
}

/// Script output is redacted but not otherwise masked (plan §7c), so no node may start a run.
/// Whatever lets one do so has to settle masking first.
#[tokio::test]
async fn no_node_token_can_run_a_script() {
    let script = NodeConfig::Script(ScriptConfig {
        language: ScriptLanguage::Python,
        source: "print(1)".into(),
        timeout_secs: None,
    });
    let state = crate::api::test_state();
    let target = mk(&state, "job", script.clone());
    let run = format!("/v1/scripts/{target}/run");

    let (status, body) = operator(&state, "POST", &run, json!({})).await;
    assert!(
        status != StatusCode::UNAUTHORIZED && status != StatusCode::NOT_FOUND,
        "the operator reaches this route, so the refusals below are about the caller: {body}"
    );

    let holders = [
        ("agent", NodeConfig::Agent(AgentConfig::default())),
        ("other", script),
    ];
    for (name, holder) in holders {
        let from = mk(&state, name, holder);
        let node = token(&state, from);
        let (status, body) = call(&state, "POST", &run, &node, json!({})).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{name}: {body}");

        for uri in [
            "/v1/cli/run".to_string(),
            format!("/v1/cli/scripts/{target}/run"),
        ] {
            let (status, body) = call(&state, "POST", &uri, &node, json!({})).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{name} {uri}: {body}");
        }
    }
}
