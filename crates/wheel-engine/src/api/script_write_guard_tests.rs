// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! No node token may create or change a script's source: with trusted script
//! execution that source runs with the project's secrets in reach.
//!
//! [`ROUTES`] lists every `/v1/cli` route. A new one fails here until it is
//! added, and one that can reach a script's config changes its source below
//! unless it goes through `script_gate::require_may_write_scripts`.

use std::collections::BTreeSet;

use axum::http::StatusCode;
use serde_json::{json, Value};
use tower::ServiceExt;
use uuid::Uuid;
use wheel_board::{
    AgentConfig, Node, NodeConfig, Position, ScriptConfig, ScriptLanguage, WireType,
};

use super::AppState;
use crate::db::board;

/// Each route with a request aimed at the script node `job`.
const ROUTES: &[(&str, &str, &str, &str)] = &[
    ("/whoami", "GET", "/whoami", ""),
    ("/connections", "GET", "/connections", ""),
    ("/ls", "GET", "/ls?node=job", ""),
    ("/list", "GET", "/list", ""),
    ("/read", "GET", "/read?addr=job", ""),
    ("/secret", "GET", "/secret?addr=job%2Fx", ""),
    ("/secret/keys", "GET", "/secret/keys?node=job", ""),
    (
        "/write",
        "POST",
        "/write",
        r#"{"addr":"job","value":"print(2)"}"#,
    ),
    ("/msg", "POST", "/msg", r#"{"to":"job","body":"print(2)"}"#),
    ("/sent", "GET", "/sent", ""),
    ("/inbox", "GET", "/inbox", ""),
    ("/rm", "POST", "/rm", r#"{"addr":"job/source"}"#),
    (
        "/query",
        "POST",
        "/query",
        r#"{"table":"job","sql":"select 1"}"#,
    ),
    ("/tool", "POST", "/tool", r#"{"node":"job","op":"write"}"#),
    ("/ctx/clear", "POST", "/ctx/clear", "{}"),
    ("/usage", "GET", "/usage", ""),
    ("/mcp/tools", "GET", "/mcp/tools", ""),
    ("/update", "POST", "/update", "{}"),
];

/// The paths the `/v1/cli` router really serves, read from its source: axum
/// cannot list them.
fn served() -> BTreeSet<String> {
    let source = include_str!("mod.rs");
    let start = source.find("fn cli_router(").expect("the cli router");
    let block = &source[start..];
    let block = &block[..block.find("\n}\n").expect("its end")];
    assert!(
        !block.contains(".nest") && !block.contains(".merge") && !block.contains(".fallback"),
        "routes added this way are not checked here"
    );
    // The control plane and the nodes' socket both mount that one router.
    let mounts = source.matches("\"/v1/cli\"").count();
    let built = source
        .matches("let cli = cli_router(state.clone())")
        .count();
    assert_eq!((mounts, built), (2, 2), "every cli mount is cli_router's");
    block
        .split(".route(")
        .skip(1)
        .map(|rest| rest.split('"').nth(1).expect("a literal path").to_string())
        .collect()
}

#[test]
fn every_cli_route_is_listed() {
    let listed: BTreeSet<String> = ROUTES.iter().map(|r| r.0.to_string()).collect();
    assert_eq!(served(), listed);
}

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

fn source_of(state: &AppState, script: Uuid) -> String {
    let conn = state.db.lock().unwrap();
    match board::get(&conn, script).unwrap().unwrap().config {
        NodeConfig::Script(c) => c.source,
        other => panic!("not a script any more: {other:?}"),
    }
}

async fn call(state: &AppState, method: &str, uri: &str, token: &str, body: &str) -> StatusCode {
    let request = axum::http::Request::builder()
        .method(method)
        .uri(format!("/v1/cli{uri}"))
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    crate::api::router(state.clone())
        .oneshot(request)
        .await
        .unwrap()
        .status()
}

/// An agent with every wire to a script it can hold, and one it cannot.
#[tokio::test]
async fn no_cli_request_from_an_agent_changes_a_scripts_source() {
    let state = crate::api::test_state();
    let script = mk(
        &state,
        "job",
        NodeConfig::Script(ScriptConfig {
            language: ScriptLanguage::Python,
            source: "print(1)".into(),
            timeout_secs: None,
        }),
    );
    let agent = mk(&state, "worker", NodeConfig::Agent(AgentConfig::default()));
    let token = {
        let conn = state.db.lock().unwrap();
        board::add_wire(&conn, agent, script, WireType::Read, None).unwrap();
        assert!(
            board::add_wire(&conn, agent, script, WireType::Write, None).is_err(),
            "an agent has no write wire to a script"
        );
        crate::db::tokens::mint(&conn, agent).unwrap().plaintext
    };

    for forced_write_wire in [false, true] {
        if forced_write_wire {
            // As if the matrix ever allowed it: the handlers still have no way in.
            state
                .db
                .lock()
                .unwrap()
                .execute(
                    "INSERT INTO wires (from_id, to_id, type, created_at) VALUES (?1, ?2, 'write', ?3)",
                    [
                        agent.to_string(),
                        script.to_string(),
                        wheel_board::Timestamp::now().to_string(),
                    ],
                )
                .unwrap();
        }
        let nodes = board::list(&state.db.lock().unwrap()).unwrap().len();
        for (_, method, uri, body) in ROUTES {
            let status = call(&state, method, uri, &token, body).await;
            assert_ne!(status, StatusCode::UNAUTHORIZED, "{uri}");
            assert_eq!(source_of(&state, script), "print(1)", "{uri}");
        }
        assert_eq!(board::list(&state.db.lock().unwrap()).unwrap().len(), nodes);

        let write = r#"{"addr":"job","value":"print(2)"}"#;
        let want = if forced_write_wire {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::FORBIDDEN
        };
        assert_eq!(call(&state, "POST", "/write", &token, write).await, want);
    }
}

/// The flag is config, and the only route that edits config wants the engine secret.
#[tokio::test]
async fn a_node_token_cannot_edit_its_own_config() {
    let state = crate::api::test_state();
    let agent = mk(&state, "worker", NodeConfig::Agent(AgentConfig::default()));
    let token = crate::db::tokens::mint(&state.db.lock().unwrap(), agent)
        .unwrap()
        .plaintext;
    let before: Value =
        serde_json::to_value(board::get(&state.db.lock().unwrap(), agent).unwrap()).unwrap();

    let body = json!({ "config": { "harness": "claude", "may_write_scripts": true } });
    let request = axum::http::Request::builder()
        .method("PATCH")
        .uri(format!("/v1/nodes/{agent}"))
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    let status = crate::api::router(state.clone())
        .oneshot(request)
        .await
        .unwrap()
        .status();

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let after =
        serde_json::to_value(board::get(&state.db.lock().unwrap(), agent).unwrap()).unwrap();
    assert_eq!(after, before);
}
