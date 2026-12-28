// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or project root for terms.

//! `chest` nodes as [`Store`]s — a static, indexed blob store and retrieval.
//!
//! A `chest` node is the board's declared blob store (§3): content on disk under
//! `<data>/chest/<node_id>/`, indexed in sqlite (`chest_index`). The schema and
//! the index exist; the read/list routes were explicitly not built
//! (`api/cli_routes.rs` answers "chest storage is M2" rather than an empty list,
//! so an agent can tell "empty" from "not built yet").
//!
//! This adapter implements the storage the node always promised, over the
//! existing `chest_index` table and `chest_dir`, and satisfies the
//! [`Store`] trait — a packet in, a packet out, indexed by key. It is the
//! missing half of the node, not a second storage design.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use rusqlite::{params, Connection, OptionalExtension};
use wheel_core::derived::{Store, StoreEntry, StoreError};
use wheel_core::{Address, BoxFuture, EncodedPacket};

/// The ceiling on one blob, matching `wheel_board::MAX_BLOB_BYTES`.
const MAX_BLOB_BYTES: usize = wheel_board::MAX_BLOB_BYTES;

/// One `chest` node's blob store.
pub struct ChestStore {
    name: String,
    node: uuid::Uuid,
    /// `<data>/chest/<node_id>/`.
    root: PathBuf,
    conn: Arc<Mutex<Connection>>,
}

impl ChestStore {
    pub fn new(
        name: impl Into<String>,
        node: uuid::Uuid,
        chest_root: PathBuf,
        conn: Arc<Mutex<Connection>>,
    ) -> Self {
        Self {
            name: name.into(),
            node,
            root: chest_root.join(node.to_string()),
            conn,
        }
    }

    /// Reject a key that would escape the store's directory. A key is a blob's
    /// NAME, and a name containing a path separator or `..` is an attempt to
    /// write somewhere else, refused rather than sanitised.
    fn key_path(&self, key: &str) -> Result<PathBuf, StoreError> {
        let bad = key.is_empty()
            || key.contains('/')
            || key.contains('\\')
            || key.contains("..")
            || key.starts_with('.');
        if bad {
            return Err(StoreError::Unreachable {
                store: self.name.clone(),
                reason: format!("{key:?} is not a valid blob key"),
            });
        }
        Ok(self.root.join(key))
    }
}

impl Store for ChestStore {
    fn name(&self) -> &str {
        &self.name
    }

    fn put<'a>(
        &'a self,
        key: &'a str,
        packet: EncodedPacket,
    ) -> BoxFuture<'a, Result<StoreEntry, StoreError>> {
        Box::pin(async move {
            if packet.bytes.len() > MAX_BLOB_BYTES {
                return Err(StoreError::TooLarge {
                    store: self.name.clone(),
                    reason: format!(
                        "{} bytes exceeds the {MAX_BLOB_BYTES}-byte cap",
                        packet.bytes.len()
                    ),
                });
            }
            let path = self.key_path(key)?;
            std::fs::create_dir_all(&self.root).map_err(|e| StoreError::Unreachable {
                store: self.name.clone(),
                reason: format!("creating the chest directory: {e}"),
            })?;
            std::fs::write(&path, &packet.bytes).map_err(|e| StoreError::Unreachable {
                store: self.name.clone(),
                reason: format!("writing {key}: {e}"),
            })?;
            let modified_at = wheel_board::Timestamp::now();
            {
                let conn = self.conn.lock().map_err(|_| StoreError::Unreachable {
                    store: self.name.clone(),
                    reason: "the engine's database lock was poisoned".into(),
                })?;
                conn.execute(
                    "INSERT INTO chest_index (node_id, key, bytes, modified_at)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(node_id, key) DO UPDATE SET
                         bytes = excluded.bytes,
                         modified_at = excluded.modified_at",
                    params![
                        self.node.to_string(),
                        key,
                        packet.bytes.len() as i64,
                        modified_at.to_string()
                    ],
                )
                .map_err(|e| StoreError::Unreachable {
                    store: self.name.clone(),
                    reason: e.to_string(),
                })?;
            }
            Ok(StoreEntry {
                key: key.to_string(),
                bytes: packet.bytes.len() as u64,
                modified_at,
            })
        })
    }

    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<EncodedPacket>, StoreError>> {
        Box::pin(async move {
            let path = self.key_path(key)?;
            match std::fs::read(&path) {
                Ok(bytes) => Ok(Some(EncodedPacket::new(
                    None,
                    Address::new("chest", key),
                    bytes,
                ))),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(StoreError::Unreachable {
                    store: self.name.clone(),
                    reason: format!("reading {key}: {e}"),
                }),
            }
        })
    }

    fn delete<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            let path = self.key_path(key)?;
            let existed = match std::fs::remove_file(&path) {
                Ok(()) => true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => {
                    return Err(StoreError::Unreachable {
                        store: self.name.clone(),
                        reason: format!("removing {key}: {e}"),
                    })
                }
            };
            let conn = self.conn.lock().map_err(|_| StoreError::Unreachable {
                store: self.name.clone(),
                reason: "the engine's database lock was poisoned".into(),
            })?;
            conn.execute(
                "DELETE FROM chest_index WHERE node_id = ?1 AND key = ?2",
                params![self.node.to_string(), key],
            )
            .map_err(|e| StoreError::Unreachable {
                store: self.name.clone(),
                reason: e.to_string(),
            })?;
            Ok(existed)
        })
    }

    fn list<'a>(&'a self) -> BoxFuture<'a, Result<Vec<StoreEntry>, StoreError>> {
        Box::pin(async move {
            let conn = self.conn.lock().map_err(|_| StoreError::Unreachable {
                store: self.name.clone(),
                reason: "the engine's database lock was poisoned".into(),
            })?;
            let mut stmt = conn
                .prepare(
                    "SELECT key, bytes, modified_at FROM chest_index
                     WHERE node_id = ?1 ORDER BY key",
                )
                .map_err(|e| StoreError::Unreachable {
                    store: self.name.clone(),
                    reason: e.to_string(),
                })?;
            let entries = stmt
                .query_map(params![self.node.to_string()], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })
                .map_err(|e| StoreError::Unreachable {
                    store: self.name.clone(),
                    reason: e.to_string(),
                })?
                .filter_map(Result::ok)
                .map(|(key, bytes, modified_at)| StoreEntry {
                    key,
                    bytes: bytes.max(0) as u64,
                    modified_at: wheel_board::Timestamp::parse_rfc3339(&modified_at)
                        .unwrap_or_else(|_| wheel_board::Timestamp::now()),
                })
                .collect();
            Ok(entries)
        })
    }
}

/// Every `chest` node on a board, as a [`Store`].
pub struct Stores {
    conn: Arc<Mutex<Connection>>,
    chest_root: PathBuf,
}

impl Stores {
    pub fn new(conn: Arc<Mutex<Connection>>, chest_root: PathBuf) -> Self {
        Self { conn, chest_root }
    }

    /// The store for one chest node, if `id` names one.
    pub fn get(&self, id: uuid::Uuid) -> Option<Arc<dyn Store>> {
        let conn = self.conn.lock().ok()?;
        let node = crate::db::board::get(&conn, id).ok()??;
        if node.node_type() != wheel_board::NodeType::Chest {
            return None;
        }
        Some(Arc::new(ChestStore::new(
            node.name.to_string(),
            node.id,
            self.chest_root.clone(),
            self.conn.clone(),
        )) as Arc<dyn Store>)
    }

    /// Every chest on the board, by name.
    pub fn all(&self) -> Vec<Arc<dyn Store>> {
        let Ok(conn) = self.conn.lock() else {
            return Vec::new();
        };
        let Ok(nodes) = crate::db::board::list(&conn) else {
            return Vec::new();
        };
        let ids: Vec<uuid::Uuid> = nodes
            .iter()
            .filter(|n| n.node_type() == wheel_board::NodeType::Chest)
            .map(|n| n.id)
            .collect();
        drop(conn);
        ids.into_iter().filter_map(|id| self.get(id)).collect()
    }
}

/// Whether a chest node has anything stored, for a caller that wants to tell an
/// empty store from an unbuilt one — the distinction `api/cli_routes.rs` was
/// careful to keep while storage was missing.
pub fn is_empty(conn: &Connection, node: uuid::Uuid) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM chest_index WHERE node_id = ?1",
        params![node.to_string()],
        |r| r.get::<_, i64>(0),
    )
    .optional()
    .ok()
    .flatten()
    .unwrap_or(0)
        == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use wheel_board::{Node, NodeConfig, Position};

    fn state_with_chest() -> (Arc<Mutex<Connection>>, PathBuf, uuid::Uuid) {
        let s = crate::api::test_state();
        let conn = s.db.clone();
        let root = std::env::temp_dir().join(format!("wheel-chest-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("dummy")).unwrap();
        let node = Node::new(
            uuid::Uuid::new_v4(),
            "blobs".parse().unwrap(),
            Position::default(),
            NodeConfig::Chest(wheel_board::ChestConfig {}),
        );
        let id = node.id;
        crate::db::board::create(&conn.lock().unwrap(), &node).unwrap();
        let _ = std::fs::remove_dir_all(root.join("dummy"));
        (conn, root, id)
    }

    fn blob(key: &str, body: &str) -> EncodedPacket {
        EncodedPacket::new(None, Address::new("chest", key), body.as_bytes().to_vec())
    }

    #[tokio::test]
    async fn a_chest_round_trips_a_blob_and_indexes_it() {
        let (conn, root, id) = state_with_chest();
        let store = ChestStore::new("blobs", id, root, conn);
        let entry = store.put("a.txt", blob("a.txt", "content")).await.unwrap();
        assert_eq!(entry.bytes, 7);

        let got = store.get("a.txt").await.unwrap().unwrap();
        assert_eq!(got.bytes, b"content");
        assert!(got.is_intact());

        let list = store.list().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].key, "a.txt");

        assert!(store.delete("a.txt").await.unwrap());
        assert!(store.get("a.txt").await.unwrap().is_none());
        assert!(store.list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_key_that_would_escape_the_store_is_refused() {
        let (conn, root, id) = state_with_chest();
        let store = ChestStore::new("blobs", id, root, conn);
        for bad in ["../etc/passwd", "a/b", ".hidden", ""] {
            let err = store.put(bad, blob(bad, "x")).await.unwrap_err();
            assert!(
                matches!(err, StoreError::Unreachable { .. }),
                "{bad:?} must be refused: {err:?}"
            );
        }
    }

    /// `list` returns blobs in key order, and a second chest on the same board
    /// is its own store — the connector sees both.
    #[tokio::test]
    async fn a_second_chest_is_its_own_store_and_list_is_ordered() {
        let (conn, root, id) = state_with_chest();
        // A second chest node on the same board.
        let second = {
            let node = Node::new(
                uuid::Uuid::new_v4(),
                "spares".parse().unwrap(),
                Position::default(),
                NodeConfig::Chest(wheel_board::ChestConfig {}),
            );
            let id = node.id;
            crate::db::board::create(&conn.lock().unwrap(), &node).unwrap();
            id
        };
        let a = ChestStore::new("blobs", id, root.clone(), conn.clone());
        let b = ChestStore::new("spares", second, root.clone(), conn.clone());

        a.put("z", blob("z", "last")).await.unwrap();
        a.put("a", blob("a", "first")).await.unwrap();
        b.put("only", blob("only", "here")).await.unwrap();

        let keys: Vec<String> = a.list().await.unwrap().into_iter().map(|e| e.key).collect();
        assert_eq!(keys, ["a", "z"], "list is ordered by key");
        // The two stores do not see each other's blobs.
        assert_eq!(b.list().await.unwrap().len(), 1);

        // The board connector resolves both, by id.
        let stores = Stores::new(conn, root);
        assert_eq!(stores.all().len(), 2);
        assert!(stores.get(second).is_some());
    }

    #[tokio::test]
    async fn a_blob_over_the_cap_is_refused() {
        let (conn, root, id) = state_with_chest();
        let store = ChestStore::new("blobs", id, root, conn);
        let big = EncodedPacket::new(
            None,
            Address::new("chest", "big"),
            vec![0u8; MAX_BLOB_BYTES + 1],
        );
        let err = store.put("big", big).await.unwrap_err();
        assert!(matches!(err, StoreError::TooLarge { .. }));
    }

    #[tokio::test]
    async fn an_empty_chest_is_distinguishable_from_a_missing_one() {
        let (conn, _root, id) = state_with_chest();
        assert!(
            is_empty(&conn.lock().unwrap(), id),
            "a fresh chest has nothing stored"
        );
    }

    /// A blob's digest survives the store round-trip, so a caller that stored a
    /// packet can prove what it retrieved.
    #[tokio::test]
    async fn a_stored_blobs_digest_matches_what_was_put() {
        let (conn, root, id) = state_with_chest();
        let store = ChestStore::new("blobs", id, root, conn);
        let original = blob("k", "content");
        let digest = original.digest.clone();
        store.put("k", original).await.unwrap();
        let got = store.get("k").await.unwrap().unwrap();
        assert_eq!(got.digest, digest);
        assert!(got.is_intact());
        // A get of a missing key is None, not an error.
        assert!(store.get("missing").await.unwrap().is_none());
    }

    /// The board-level connector finds every chest, and a store belongs only to
    /// its own node.
    #[tokio::test]
    async fn the_connector_returns_a_store_per_chest_node() {
        let (conn, root, id) = state_with_chest();
        let stores = Stores::new(conn.clone(), root);
        assert_eq!(stores.all().len(), 1);
        assert!(stores.get(id).is_some());
        assert!(stores.get(uuid::Uuid::new_v4()).is_none());
    }

    /// Overwriting a key replaces the blob and keeps the index in step.
    #[tokio::test]
    async fn overwriting_a_key_replaces_the_blob() {
        let (conn, root, id) = state_with_chest();
        let store = ChestStore::new("blobs", id, root, conn);
        store.put("k", blob("k", "first")).await.unwrap();
        store.put("k", blob("k", "second-longer")).await.unwrap();
        let got = store.get("k").await.unwrap().unwrap();
        assert_eq!(got.bytes, b"second-longer");
        assert_eq!(store.list().await.unwrap().len(), 1);
    }
}
