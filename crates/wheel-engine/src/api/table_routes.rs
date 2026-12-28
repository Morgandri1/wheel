// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Table-node routes for the UI (§4).
//!
//! These are the operator's view, authenticated with the engine secret rather
//! than a node token: the UI is not a node and has no wires, so there is no
//! wire check here. Agents reach the same data through `/v1/cli/*`, which does.

use axum::{
    extract::{Path, Query, State},
    Json,
};
use serde::Deserialize;
use uuid::Uuid;

use super::{ApiError, ApiResult, AppState};
use crate::db::{board, tables};

#[derive(Debug, Deserialize)]
pub struct Paging {
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub offset: Option<usize>,
}

fn table_node(s: &AppState, id: Uuid) -> ApiResult<(wheel_board::Node, wheel_board::TableConfig)> {
    let conn = s.db.lock().map_err(|_| ApiError::internal("db poisoned"))?;
    let node = board::get(&conn, id)
        .map_err(|e| ApiError::internal(e.to_string()))?
        .ok_or_else(|| ApiError::not_found(id.to_string()))?;
    let cfg = match &node.config {
        wheel_board::NodeConfig::Table(c) => c.clone(),
        other => {
            return Err(ApiError::invalid(format!(
                "not a table node (it is {} {})",
                other.node_type().article(),
                other.node_type()
            )))
        }
    };
    Ok((node, cfg))
}

/// `GET /v1/tables/:id/rows?limit&offset`
pub async fn rows(
    State(s): State<AppState>,
    Path(id): Path<Uuid>,
    Query(p): Query<Paging>,
) -> ApiResult<Json<serde_json::Value>> {
    let (node, cfg) = table_node(&s, id)?;
    let limit = p.limit.unwrap_or(100).min(tables::MAX_ROWS);
    let offset = p.offset.unwrap_or(0);

    let conn = s.db.lock().map_err(|_| ApiError::internal("db poisoned"))?;
    let rows = tables::list_rows(&conn, &node.name, &cfg, limit, offset)
        .map_err(|e| ApiError::invalid(e.to_string()))?;
    let total = tables::count_rows(&conn, &node.name).unwrap_or(0);

    Ok(Json(serde_json::json!({
        "node": node.name,
        // The UI renders a header per column, and `key` is implicit in the
        // config but real in every row.
        "columns": std::iter::once(serde_json::json!({
                "name": tables::KEY_COLUMN, "type": "text"
            }))
            .chain(cfg.columns.iter().map(|c| serde_json::json!({
                "name": c.name.as_str(), "type": c.column_type
            })))
            .collect::<Vec<_>>(),
        "rows": rows,
        "total": total,
        "limit": limit,
        "offset": offset,
    })))
}

#[derive(Debug, Deserialize)]
pub struct QueryBody {
    pub sql: String,
}

/// `POST /v1/tables/:id/query` — read-only SQL, scoped to this table.
///
/// The operator gets exactly the same box an agent does. Widening it for the
/// UI would mean two SQL surfaces to keep safe instead of one.
pub async fn query(
    State(s): State<AppState>,
    Path(id): Path<Uuid>,
    Json(body): Json<QueryBody>,
) -> ApiResult<Json<serde_json::Value>> {
    let (node, _cfg) = table_node(&s, id)?;
    let table = tables::table_name(&node.name).map_err(|e| ApiError::invalid(e.to_string()))?;
    let rows = tables::query(&s.cfg.db_path(), &table, &body.sql)
        .map_err(|e| ApiError::invalid(e.to_string()))?;
    Ok(Json(serde_json::json!({ "node": node.name, "rows": rows })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;
    use wheel_board::{Column, ColumnType, Ident, NodeConfig, TableConfig};

    /// A table node with one text column, stored in the board and its sqlite
    /// table created.
    fn table_node(state: &AppState) -> (Uuid, wheel_board::NodeName, TableConfig) {
        let cfg = TableConfig {
            columns: vec![Column {
                name: Ident::new("body").unwrap(),
                column_type: ColumnType::Text,
            }],
        };
        let name: wheel_board::NodeName = "notes".parse().unwrap();
        let node = wheel_board::Node::new(
            Uuid::new_v4(),
            name.clone(),
            wheel_board::Position::default(),
            NodeConfig::Table(cfg.clone()),
        );
        let conn = state.db.lock().unwrap();
        board::create(&conn, &node).unwrap();
        tables::create(&conn, &name, &cfg).unwrap();
        (node.id, name, cfg)
    }

    /// Call the router and read the answer.
    async fn call(
        state: &AppState,
        method: &str,
        uri: &str,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, serde_json::Value) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(
                "authorization",
                format!("Bearer {}", state.cfg.engine_secret),
            )
            .header("content-type", "application/json")
            .body(match body {
                Some(v) => Body::from(v.to_string()),
                None => Body::empty(),
            })
            .unwrap();
        let response = super::super::router(state.clone())
            .oneshot(request)
            .await
            .expect("the router answers");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body");
        let json = if bytes.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null)
        };
        (status, json)
    }

    /// The rows route returns the columns — the key column first, because it
    /// is implicit in the config but real in every row — and the rows
    /// themselves.
    #[tokio::test]
    async fn the_rows_route_returns_the_columns_and_the_rows() {
        let state = super::super::test_state();
        let (id, name, cfg) = table_node(&state);
        {
            let conn = state.db.lock().unwrap();
            tables::put_row(
                &conn,
                &name,
                &cfg,
                "k1",
                &serde_json::json!({ "body": "hello" }),
            )
            .unwrap();
        }

        let (status, json) = call(&state, "GET", &format!("/v1/tables/{id}/rows"), None).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["node"], "notes");
        // The key column comes first, then the declared ones.
        let columns = json["columns"].as_array().unwrap();
        assert_eq!(columns[0]["name"], "key");
        assert_eq!(columns[1]["name"], "body");
        assert_eq!(json["total"], 1);
        assert_eq!(json["rows"].as_array().unwrap().len(), 1);
        // The default page size and offset are reported, so a client can tell
        // "one row" from "one row of an unknown total".
        assert_eq!(json["limit"], 100);
        assert_eq!(json["offset"], 0);
    }

    /// A page size above the cap is clamped rather than refused: the cap
    /// exists to bound the work, and a caller asking for more than the cap
    /// gets the cap — the answer is still correct, just smaller.
    #[tokio::test]
    async fn a_limit_above_the_cap_is_clamped_to_it() {
        let state = super::super::test_state();
        let (id, _name, _cfg) = table_node(&state);
        let (status, json) = call(
            &state,
            "GET",
            &format!("/v1/tables/{id}/rows?limit={}", tables::MAX_ROWS + 1),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["limit"], tables::MAX_ROWS);
    }

    /// A node that is not a table is refused, and the refusal says what it
    /// actually is — "not found" would send the operator looking in the wrong
    /// place.
    #[tokio::test]
    async fn a_node_that_is_not_a_table_is_refused_and_named() {
        let state = super::super::test_state();
        let node = wheel_board::Node::new(
            Uuid::new_v4(),
            "writer".parse().unwrap(),
            wheel_board::Position::default(),
            NodeConfig::Ctx(wheel_board::CtxConfig {
                markdown: "# hi".into(),
            }),
        );
        {
            let conn = state.db.lock().unwrap();
            board::create(&conn, &node).unwrap();
        }
        let (status, json) =
            call(&state, "GET", &format!("/v1/tables/{}/rows", node.id), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
        assert!(
            json["error"]["message"]
                .as_str()
                .unwrap()
                .contains("not a table node"),
            "{json}"
        );
    }

    /// A node that does not exist is a 404, not an empty answer: the operator
    /// asked about a node that is not on the board.
    #[tokio::test]
    async fn a_node_that_does_not_exist_is_not_found() {
        let state = super::super::test_state();
        let missing = Uuid::new_v4();
        let (status, json) = call(&state, "GET", &format!("/v1/tables/{missing}/rows"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{json}");
    }

    /// The query route runs the operator's SQL against this table and returns
    /// the rows it produced.
    ///
    /// The query route opens a SECOND, read-only connection to the database
    /// FILE — which is the whole point of it: user SQL never touches the
    /// engine's own connection. So this test needs a file-backed database, not
    /// the in-memory one every other route test uses.
    #[tokio::test]
    async fn the_query_route_runs_the_sql_against_the_table() {
        let state = super::super::test_state_on_disk();
        let (id, name, cfg) = table_node(&state);
        {
            let conn = state.db.lock().unwrap();
            tables::put_row(
                &conn,
                &name,
                &cfg,
                "k1",
                &serde_json::json!({ "body": "hello" }),
            )
            .unwrap();
        }
        let (status, json) = call(
            &state,
            "POST",
            &format!("/v1/tables/{id}/query"),
            Some(serde_json::json!({ "sql": "SELECT key FROM t_notes" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["node"], "notes");
        assert_eq!(json["rows"].as_array().unwrap().len(), 1);
    }

    /// The query route is READ-ONLY: SQL that would write is refused. The
    /// operator gets the same box an agent does, and the box has one rule.
    #[tokio::test]
    async fn the_query_route_refuses_sql_that_would_write() {
        let state = super::super::test_state_on_disk();
        let (id, _name, _cfg) = table_node(&state);
        let (status, json) = call(
            &state,
            "POST",
            &format!("/v1/tables/{id}/query"),
            Some(serde_json::json!({ "sql": "DELETE FROM t_notes" })),
        )
        .await;
        assert!(
            status == StatusCode::BAD_REQUEST || status == StatusCode::INTERNAL_SERVER_ERROR,
            "a writing statement must be refused: {status:?} {json}"
        );
    }
}
