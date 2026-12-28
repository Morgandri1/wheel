// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

use super::{
    cli_routes::await_tests::{agent, fake_state},
    AppState,
};
use axum::{
    body::{to_bytes, Body},
    http::{HeaderMap, Request, StatusCode},
};
use serde_json::{json, Value};
use tower::ServiceExt;
use wheel_board::{Node, NodeConfig, Position, WireType};

async fn call(
    s: &AppState,
    headers: &HeaderMap,
    method: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(format!("/v1/cli/{path}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    request.headers_mut().extend(headers.clone());
    let response = super::router(s.clone()).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 2_000_000).await.unwrap();
    let value =
        serde_json::from_slice(&bytes).unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)));
    (status, value)
}

fn node(s: &AppState, owner: uuid::Uuid, name: &str, cfg: Value) -> Node {
    let config: NodeConfig = serde_json::from_value(cfg).unwrap();
    let node = Node::new(
        uuid::Uuid::new_v4(),
        name.parse().unwrap(),
        Position::default(),
        config,
    );
    let db = s.db.lock().unwrap();
    crate::db::board::create(&db, &node).unwrap();
    if let NodeConfig::Table(cfg) = &node.config {
        crate::db::tables::create(&db, &node.name, cfg).unwrap();
    }
    for ty in [WireType::Read, WireType::Write] {
        if ty == WireType::Write && matches!(node.config, NodeConfig::Tool(_)) {
            continue;
        }
        crate::db::board::add_wire(&db, owner, node.id, ty, None).unwrap();
    }
    node
}

#[tokio::test]
async fn cli_table_lifecycle_preserves_values_and_reports_missing_rows() {
    let (s, dir) = fake_state("cli-table-contract");
    let (owner, headers) = agent(&s, "writer");
    node(
        &s,
        owner,
        "records",
        json!({"type":"table","config":{"columns":[{"name":"text","type":"text"}]}}),
    );
    let (status, result) = call(
        &s,
        &headers,
        "POST",
        "write",
        json!({"addr":"records/first","value":"{\"text\":\"hello\"}"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let (status, result) = call(&s, &headers, "GET", "read?addr=records/first", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["value"]["text"], "hello");
    let (_, result) = call(
        &s,
        &headers,
        "GET",
        "read?addr=records&limit=1&offset=0",
        Value::Null,
    )
    .await;
    assert_eq!(result["rows"].as_array().unwrap().len(), 1);
    let (_, result) = call(
        &s,
        &headers,
        "GET",
        "ls?node=records&prefix=fi",
        Value::Null,
    )
    .await;
    assert_eq!(result["keys"], json!(["first"]));
    for (body, expected) in [
        (
            json!({"addr":"records","value":"{}"}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"addr":"records/bad","value":"not-json"}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"addr":"records/bad","value":"{\"unknown\":1}"}),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let (status, result) = call(&s, &headers, "POST", "write", body).await;
        assert_eq!(status, expected, "{result}");
    }
    for expected in [true, false] {
        let (status, result) =
            call(&s, &headers, "POST", "rm", json!({"addr":"records/first"})).await;
        assert_eq!(status, StatusCode::OK, "{result}");
        assert_eq!(result["removed"], expected);
    }
    let (status, _) = call(&s, &headers, "GET", "read?addr=records/first", Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(&s, &headers, "POST", "rm", json!({"addr":"records"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    drop(s);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn cli_discovery_and_context_writes_obey_the_current_wires() {
    let (s, dir) = fake_state("cli-discovery-contract");
    let (owner, headers) = agent(&s, "reader");
    let ctx = node(
        &s,
        owner,
        "notes",
        json!({"type":"ctx","config":{"markdown":"before"}}),
    );
    let (peer, _) = agent(&s, "peer");
    crate::db::board::add_wire(&s.db.lock().unwrap(), peer, owner, WireType::Send, None).unwrap();
    for path in ["whoami", "connections", "ls", "list", "mcp/tools", "usage"] {
        let (status, body) = call(&s, &headers, "GET", path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
    }
    let (_, result) = call(&s, &headers, "GET", "connections", Value::Null).await;
    assert!(result["wires"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v["direction"] == "in" && v["peer"] == "peer"));
    let (_, result) = call(&s, &headers, "GET", "list", Value::Null).await;
    assert_eq!(result["agents"].as_array().unwrap().len(), 2);
    let (status, result) = call(
        &s,
        &headers,
        "POST",
        "write",
        json!({"addr":"notes","value":"after"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let (_, result) = call(&s, &headers, "GET", "read?addr=notes", Value::Null).await;
    assert_eq!(result["value"], "after");
    let (status, result) = call(&s, &headers, "POST", "ctx/clear", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["cleared"], true);
    crate::db::board::remove_wire(&s.db.lock().unwrap(), owner, ctx.id, WireType::Read).unwrap();
    let (status, result) = call(&s, &headers, "GET", "read?addr=notes", Value::Null).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{result}");
    let (status, _) = call(&s, &headers, "GET", "read?addr=absent", Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    s.supervisor
        .stop(owner, wheel_std_extensions::supervisor::StopReason::User)
        .await
        .unwrap();
    drop(s);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn cli_tool_discovery_and_dry_run_reject_wrong_node_types() {
    let (s, dir) = fake_state("cli-tool-contract");
    let (owner, headers) = agent(&s, "caller");
    node(
        &s,
        owner,
        "notes",
        json!({"type":"ctx","config":{"markdown":"text"}}),
    );
    node(
        &s,
        owner,
        "service",
        json!({"type":"tool","config":{
            "kind":"http","source":{"format":"manual","imported_at":"2026-01-01T00:00:00Z"},
            "base_url":"https://example.com","operations":[{"id":"fetch","method":"GET","path":"/items"}]
        }}),
    );
    let (status, result) = call(&s, &headers, "GET", "tool?node=service", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["tool"], "service");
    let (status, result) = call(
        &s,
        &headers,
        "POST",
        "tool",
        json!({"node":"service","op":"fetch","args":{},"curl":true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert!(result["curl"]
        .as_str()
        .unwrap()
        .contains("https://example.com/items"));
    let (status, result) = call(
        &s,
        &headers,
        "POST",
        "tool",
        json!({"node":"service","op":"absent","args":{},"curl":true}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{result}");
    for (method, path, body) in [
        ("GET", "tool?node=notes", Value::Null),
        (
            "POST",
            "tool",
            json!({"node":"notes","op":"fetch","args":{}}),
        ),
        ("POST", "query", json!({"table":"notes","sql":"SELECT 1"})),
        ("POST", "rm", json!({"addr":"notes"})),
    ] {
        let (status, result) = call(&s, &headers, method, path, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {result}");
    }
    drop(s);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn control_plane_restart_clear_and_log_pagination_preserve_agent_identity() {
    use super::agent_routes;
    use axum::extract::{Path, Query, State};
    let (s, dir) = fake_state("agent-lifecycle-contract");
    let (id, _) = agent(&s, "worker");
    for route in ["restart", "clear", "stop"] {
        let response = match route {
            "restart" => agent_routes::restart(State(s.clone()), Path(id)).await,
            "clear" => agent_routes::clear(State(s.clone()), Path(id)).await,
            _ => agent_routes::stop(State(s.clone()), Path(id)).await,
        }
        .unwrap()
        .0;
        assert!(response["status"].is_string(), "{response}");
        assert!(crate::db::board::get(&s.db.lock().unwrap(), id)
            .unwrap()
            .is_some());
    }
    {
        let conn = s.db.lock().unwrap();
        conn.execute("DELETE FROM logs WHERE node_id=?1", [id.to_string()])
            .unwrap();
        for (seq, stream) in [(1, "stdout"), (2, "stderr"), (3, "stdout")] {
            conn.execute(
                "INSERT INTO logs(node_id,seq,stream,at,text) VALUES(?1,?2,?3,?4,?5)",
                rusqlite::params![
                    id.to_string(),
                    seq,
                    stream,
                    "2026-01-01T00:00:00Z",
                    format!("line-{seq}")
                ],
            )
            .unwrap();
        }
    }
    let result = agent_routes::log(
        State(s.clone()),
        axum::http::HeaderMap::new(),
        Path(id),
        Query(serde_json::from_value(json!({"since":1,"limit":1,"stream":"stdout"})).unwrap()),
    )
    .await
    .unwrap()
    .0;
    assert_eq!(result["lines"][0]["text"], "line-3");
    assert_eq!(result["lines"].as_array().unwrap().len(), 1);
    assert!(agent_routes::log(
        State(s.clone()),
        axum::http::HeaderMap::new(),
        Path(id),
        Query(serde_json::from_value(json!({"stream":"unknown"})).unwrap())
    )
    .await
    .is_err());
    s.supervisor
        .stop(id, wheel_std_extensions::supervisor::StopReason::User)
        .await
        .unwrap();
    drop(s);
    std::fs::remove_dir_all(dir).unwrap();
}

async fn control(s: &AppState, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(format!("/v1/{path}"))
        .header("authorization", format!("Bearer {}", s.cfg.engine_secret))
        .header("x-wheel-actor-tier", "admin")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = super::router(s.clone()).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 2_000_000).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn context_content_endpoint_changes_only_markdown_and_validates_its_target() {
    let (s, dir) = fake_state("content-contract");
    let (owner, _) = agent(&s, "owner");
    let ctx = node(
        &s,
        owner,
        "context",
        json!({"type":"ctx","config":{"markdown":"old"}}),
    );
    let path = format!("nodes/{}/content", ctx.id);
    let (status, result) = control(&s, "PUT", &path, json!({"markdown":"new"})).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["name"], "context");
    assert_eq!(result["config"]["markdown"], "new");
    assert_eq!(
        result["position"],
        serde_json::to_value(ctx.position).unwrap()
    );
    let (status, result) = control(
        &s,
        "PUT",
        &path,
        json!({"markdown":"x".repeat(wheel_board::MAX_VALUE_BYTES+1)}),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{result}");
    let (status, result) = control(
        &s,
        "PUT",
        &format!("nodes/{owner}/content"),
        json!({"markdown":"wrong type"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{result}");
    let (status, _) = control(
        &s,
        "PUT",
        &format!("nodes/{}/content", uuid::Uuid::new_v4()),
        json!({"markdown":"missing"}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let stored = crate::db::board::get(&s.db.lock().unwrap(), ctx.id)
        .unwrap()
        .unwrap();
    assert!(matches!(stored.config, NodeConfig::Ctx(c) if c.markdown == "new"));
    let (status, result) = control(&s, "DELETE", &format!("nodes/{}", ctx.id), Value::Null).await;
    assert!(status.is_success(), "{result}");
    assert!(crate::db::board::get(&s.db.lock().unwrap(), ctx.id)
        .unwrap()
        .is_none());
    let (status, _) = control(&s, "DELETE", &format!("nodes/{}", ctx.id), Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    drop(s);
    std::fs::remove_dir_all(dir).unwrap();
}
