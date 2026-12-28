// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! `table` nodes as [`Database`]s.
//!
//! A table node already *is* a static database with a running connector (§3): a
//! schema authored on the board, backed by a real sqlite table, reachable
//! through `wheel table query`. This adapter is the thin bridge from that to the
//! [`Database`] trait, so code that only knows the trait can read rows without
//! knowing a node type or a connection exists.

use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use wheel_board::NodeName;
use wheel_core::derived::{Database, QueryError, QueryResult, Row};
use wheel_core::BoxFuture;

use crate::db::tables;

/// The engine's [`Database`] implementation for one table node.
pub struct TableDatabase {
    name: String,
    /// The node's board name, which is what the backing sqlite table is derived
    /// from (`t_<name>`).
    node_name: NodeName,
    /// The node's authored schema. The engine's table helpers take it on every
    /// call, so the adapter carries it rather than re-reading the board per
    /// row.
    config: wheel_board::TableConfig,
    conn: Arc<Mutex<Connection>>,
    /// The table's path on disk, for the read-only query door.
    db_path: std::path::PathBuf,
}

impl TableDatabase {
    pub fn new(
        node_name: NodeName,
        config: wheel_board::TableConfig,
        conn: Arc<Mutex<Connection>>,
        db_path: std::path::PathBuf,
    ) -> Self {
        Self {
            name: node_name.to_string(),
            node_name,
            config,
            conn,
            db_path,
        }
    }
}

impl Database for TableDatabase {
    fn name(&self) -> &str {
        &self.name
    }

    fn columns(&self) -> Vec<String> {
        // `PRAGMA table_info` over the backing table, so the answer is the
        // schema that actually exists rather than a re-read of a config.
        let Ok(conn) = self.conn.lock() else {
            return Vec::new();
        };
        let Ok(table) = tables::table_name(&self.node_name) else {
            return Vec::new();
        };
        let Ok(mut stmt) = conn.prepare(&format!("PRAGMA table_info({table})")) else {
            return Vec::new();
        };
        stmt.query_map([], |r| r.get::<_, String>(1))
            .map(|rows| rows.filter_map(Result::ok).collect())
            .unwrap_or_default()
    }

    fn query<'a>(&'a self, sql: &'a str) -> BoxFuture<'a, Result<QueryResult, QueryError>> {
        Box::pin(async move {
            let table = tables::table_name(&self.node_name).map_err(|e| QueryError::Rejected {
                database: self.name.clone(),
                reason: e.to_string(),
            })?;
            // The read-only door the engine already opens for user SQL: a
            // separate connection, an authorizer, a deadline. Reached through
            // `tables::query`, so this adapter cannot accidentally grant more
            // than `wheel table query` does.
            let value =
                tables::query(&self.db_path, &table, sql).map_err(|e| QueryError::Rejected {
                    database: self.name.clone(),
                    reason: e.to_string(),
                })?;
            Ok(query_result_from_value(value))
        })
    }

    fn upsert<'a>(&'a self, key: &'a str, row: Row) -> BoxFuture<'a, Result<(), QueryError>> {
        Box::pin(async move {
            let conn = self.conn.lock().map_err(|_| QueryError::Unreachable {
                database: self.name.clone(),
                reason: "the engine's database lock was poisoned".into(),
            })?;
            tables::put_row(
                &conn,
                &self.node_name,
                &self.config,
                key,
                &serde_json::Value::Object(row),
            )
            .map(|_| ())
            .map_err(|e| QueryError::Rejected {
                database: self.name.clone(),
                reason: e.to_string(),
            })
        })
    }

    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<Row>, QueryError>> {
        Box::pin(async move {
            let conn = self.conn.lock().map_err(|_| QueryError::Unreachable {
                database: self.name.clone(),
                reason: "the engine's database lock was poisoned".into(),
            })?;
            tables::get_row(&conn, &self.node_name, &self.config, key)
                .map(|row| row.and_then(|v| v.as_object().cloned()))
                .map_err(|e| QueryError::Rejected {
                    database: self.name.clone(),
                    reason: e.to_string(),
                })
        })
    }

    fn delete<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<bool, QueryError>> {
        Box::pin(async move {
            let conn = self.conn.lock().map_err(|_| QueryError::Unreachable {
                database: self.name.clone(),
                reason: "the engine's database lock was poisoned".into(),
            })?;
            tables::delete_row(&conn, &self.node_name, key).map_err(|e| QueryError::Rejected {
                database: self.name.clone(),
                reason: e.to_string(),
            })
        })
    }

    fn count(&self) -> BoxFuture<'_, Result<u64, QueryError>> {
        Box::pin(async move {
            let conn = self.conn.lock().map_err(|_| QueryError::Unreachable {
                database: self.name.clone(),
                reason: "the engine's database lock was poisoned".into(),
            })?;
            tables::count_rows(&conn, &self.node_name).map_err(|e| QueryError::Rejected {
                database: self.name.clone(),
                reason: e.to_string(),
            })
        })
    }
}

/// Turn the JSON the engine's `tables::query` returns into a [`QueryResult`].
///
/// `tables::query` returns a bare JSON array of row objects (`Value::Array`),
/// each keyed by column name. The column list is taken from the first row's own
/// keys, in the order sqlite reported them — this is a re-shaping of what the
/// engine already fetched, never a second query.
fn query_result_from_value(value: serde_json::Value) -> QueryResult {
    let rows: Vec<Row> = value
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_object().cloned()).collect())
        .unwrap_or_default();
    let columns = rows
        .first()
        .map(|r| r.keys().cloned().collect())
        .unwrap_or_default();
    QueryResult { columns, rows }
}

/// Every `table` node on a board, as a [`Database`]. The connector the engine
/// hands to anything that wants "the databases".
pub struct Databases {
    conn: Arc<Mutex<Connection>>,
    db_path: std::path::PathBuf,
}

impl Databases {
    pub fn new(conn: Arc<Mutex<Connection>>, db_path: std::path::PathBuf) -> Self {
        Self { conn, db_path }
    }

    /// The database for one table node, if `id` names one.
    pub fn get(&self, id: uuid::Uuid) -> Option<Arc<dyn Database>> {
        let conn = self.conn.lock().ok()?;
        let node = crate::db::board::get(&conn, id).ok()??;
        let wheel_board::NodeConfig::Table(config) = &node.config else {
            return None;
        };
        Some(Arc::new(TableDatabase::new(
            node.name.clone(),
            config.clone(),
            self.conn.clone(),
            self.db_path.clone(),
        )) as Arc<dyn Database>)
    }

    /// Every table node on the board, by name.
    pub fn all(&self) -> Vec<Arc<dyn Database>> {
        let Ok(conn) = self.conn.lock() else {
            return Vec::new();
        };
        let Ok(nodes) = crate::db::board::list(&conn) else {
            return Vec::new();
        };
        drop(conn);
        nodes
            .iter()
            .filter(|n| n.node_type() == wheel_board::NodeType::Table)
            .filter_map(|n| self.get(n.id))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wheel_board::{AgentConfig, Node, NodeConfig, Position};

    fn state() -> (
        crate::api::AppState,
        Arc<Mutex<Connection>>,
        std::path::PathBuf,
    ) {
        let s = crate::api::test_state();
        let path = s.cfg.db_path();
        let db = s.db.clone();
        (s, db, path)
    }

    fn table_node(
        conn: &Connection,
        name: &str,
        columns: &[(&str, &str)],
    ) -> (NodeName, wheel_board::TableConfig) {
        let cfg = wheel_board::TableConfig {
            columns: columns
                .iter()
                .map(|(n, t)| wheel_board::Column {
                    name: wheel_board::Ident::new(*n).unwrap(),
                    column_type: match *t {
                        "integer" => wheel_board::ColumnType::Integer,
                        _ => wheel_board::ColumnType::Text,
                    },
                })
                .collect(),
        };
        let node = Node::new(
            uuid::Uuid::new_v4(),
            name.parse().unwrap(),
            Position::default(),
            NodeConfig::Table(cfg.clone()),
        );
        crate::db::board::create(conn, &node).unwrap();
        tables::create(conn, &node.name, &cfg).unwrap();
        (node.name, cfg)
    }

    #[tokio::test]
    async fn a_table_node_is_a_database_that_round_trips_a_row() {
        let (_s, conn, path) = state();
        let (name, cfg) = {
            let c = conn.lock().unwrap();
            table_node(&c, "notes", &[("body", "text")])
        };
        let db = TableDatabase::new(name, cfg, conn.clone(), path);

        // The key comes from the row ADDRESS, not the body (`tables::put_row`
        // refuses a `key` field), so the row carries only its columns.
        let mut row = Row::new();
        row.insert("body".into(), serde_json::json!("hello"));
        Database::upsert(&db, "k1", row).await.unwrap();

        let got = Database::get(&db, "k1").await.unwrap().unwrap();
        assert_eq!(got["body"], serde_json::json!("hello"));
        assert_eq!(Database::count(&db).await.unwrap(), 1);
        assert!(Database::delete(&db, "k1").await.unwrap());
        assert!(Database::get(&db, "k1").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_database_reports_the_columns_that_actually_exist() {
        let (_s, conn, path) = state();
        let (name, cfg) = {
            let c = conn.lock().unwrap();
            table_node(&c, "thing", &[("a", "text"), ("b", "integer")])
        };
        let db = TableDatabase::new(name, cfg, conn.clone(), path);
        let cols = Database::columns(&db);
        // `key` is the implicit primary key, then the configured columns.
        assert!(cols.contains(&"key".to_string()), "{cols:?}");
        assert!(cols.contains(&"a".to_string()), "{cols:?}");
        assert!(cols.contains(&"b".to_string()), "{cols:?}");
    }

    /// `tables::query` opens its own READ-ONLY connection to the db FILE, so
    /// this test needs a file-backed database rather than the in-memory one
    /// `test_state` uses — the read-only door cannot open a database that has
    /// no path.
    #[tokio::test]
    async fn a_query_through_the_database_trait_reads_the_table() {
        let dir = std::env::temp_dir().join(format!("wheel-dbquery-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("wheel.db");
        let conn = Arc::new(Mutex::new(crate::db::open(&path).unwrap()));

        let (name, cfg) = {
            let c = conn.lock().unwrap();
            table_node(&c, "logs", &[("msg", "text")])
        };
        let db = TableDatabase::new(name, cfg, conn.clone(), path);
        let mut row = Row::new();
        row.insert("msg".into(), serde_json::json!("one"));
        Database::upsert(&db, "r1", row).await.unwrap();

        let result = Database::query(&db, "SELECT key, msg FROM t_logs")
            .await
            .unwrap();
        assert!(
            result.columns.contains(&"msg".to_string()),
            "{:?}",
            result.columns
        );
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0]["msg"], serde_json::json!("one"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_table_nodes_are_databases() {
        let (_s, conn, path) = state();
        {
            let c = conn.lock().unwrap();
            let agent = Node::new(
                uuid::Uuid::new_v4(),
                "worker".parse().unwrap(),
                Position::default(),
                NodeConfig::Agent(AgentConfig::default()),
            );
            crate::db::board::create(&c, &agent).unwrap();
        }
        let dbs = Databases::new(conn, path);
        assert!(dbs.all().is_empty());
    }

    /// The board-level connector finds every table node, and a store belongs
    /// only to the node it was built for.
    #[tokio::test]
    async fn the_connector_returns_a_database_per_table_node() {
        let (_s, conn, path) = state();
        let id = {
            let c = conn.lock().unwrap();
            let (name, _cfg) = table_node(&c, "notes", &[("body", "text")]);
            let node = crate::db::board::get_by_name(&c, name.as_str())
                .unwrap()
                .unwrap();
            node.id
        };
        let dbs = Databases::new(conn.clone(), path.clone());
        assert_eq!(dbs.all().len(), 1);
        assert!(dbs.get(id).is_some());

        // A database for a non-table id is `None`, not a panic.
        assert!(dbs.get(uuid::Uuid::new_v4()).is_none());

        // Two table nodes yield two databases.
        {
            let c = conn.lock().unwrap();
            table_node(&c, "logs", &[("msg", "text")]);
        }
        assert_eq!(dbs.all().len(), 2);

        // A delete of a missing key reports false rather than erroring.
        let (name, cfg) = {
            let c = conn.lock().unwrap();
            table_node(&c, "delety", &[("a", "text")])
        };
        let db = TableDatabase::new(name, cfg, conn.clone(), path);
        assert!(!Database::delete(&db, "no-such").await.unwrap());
    }

    /// A query that is not read-only, or is not one statement, is refused by
    /// the read-only door and reported as a rejection, not a panic.
    #[tokio::test]
    async fn a_non_readonly_query_is_rejected() {
        let dir = std::env::temp_dir().join(format!("wheel-dbrej-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("wheel.db");
        let conn = Arc::new(Mutex::new(crate::db::open(&path).unwrap()));
        let (name, cfg) = {
            let c = conn.lock().unwrap();
            table_node(&c, "guard", &[("a", "text")])
        };
        let db = TableDatabase::new(name, cfg, conn.clone(), path);
        // A write through the read-only door.
        let err = Database::query(&db, "DELETE FROM t_guard")
            .await
            .unwrap_err();
        assert!(matches!(err, QueryError::Rejected { .. }), "{err:?}");
        // Two statements.
        let err = Database::query(&db, "SELECT 1; DROP TABLE t_guard")
            .await
            .unwrap_err();
        assert!(matches!(err, QueryError::Rejected { .. }), "{err:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A write of an unknown column is refused with the column named, not a
    /// silent no-op.
    #[tokio::test]
    async fn a_write_of_an_unknown_column_is_refused() {
        let (_s, conn, path) = state();
        let (name, cfg) = {
            let c = conn.lock().unwrap();
            table_node(&c, "typed", &[("a", "text")])
        };
        let db = TableDatabase::new(name, cfg, conn.clone(), path);
        let mut row = Row::new();
        row.insert("nope".into(), serde_json::json!("x"));
        let err = Database::upsert(&db, "k", row).await.unwrap_err();
        assert!(
            matches!(err, QueryError::Rejected { ref reason, .. } if reason.contains("nope")),
            "{err:?}"
        );
    }
}
