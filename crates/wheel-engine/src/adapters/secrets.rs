// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or project root for terms.

//! `vault` nodes as [`SecretStore`]s.
//!
//! The vault is the engine's existing encrypted store (`crate::vault`): AES-256-
//! GCM with AAD binding a ciphertext to its exact row, values write-only, key
//! NAMES the only thing a board may show. All of that stays. What the
//! [`SecretStore`] trait adds is the *context* rule made structural: the engine's
//! vault has no method that returns a value without saying who is asking, and
//! [`SecretContext`] is where that answer lives, so "an agent must not read a
//! secret" is a type-level absence rather than a convention.
//!
//! ## Mapping contexts to what the engine already does
//!
//! The engine's own rules decide which [`SecretContext`]s a store permits, and
//! they are the ones already in the code:
//!
//! - [`SpawnEnv`](SecretContext::SpawnEnv) and
//!   [`CredentialFile`](SecretContext::CredentialFile) — permitted. This is
//!   how a vaulted credential reaches a child (`vault::env_for_spawn`), which
//!   is a release *to the engine*, performed while the agent never sees a get.
//! - [`InboundAuth`](SecretContext::InboundAuth) — permitted. An endpoint's
//!   bearer check (`api/ingress.rs::resolve_secret`) compares against a value
//!   and never hands it to the caller.
//! - [`Operator`](SecretContext::Operator) — permitted only on a deployment
//!   that opted in. The engine has no route that returns a value to a UI, and
//!   this default keeps it that way.

use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use wheel_core::derived::{SecretContext, SecretError, SecretStore, SecretValue};
use wheel_core::BoxFuture;

use crate::vault::{self, VaultKey};

/// The [`SecretContext`]s the engine's vault permits.
///
/// [`Operator`](SecretContext::Operator) is deliberately absent: there is no
/// route today that shows a value, and this is the list that keeps a future one
/// from adding itself.
const PERMITTED: &[SecretContext] = &[
    SecretContext::SpawnEnv,
    SecretContext::CredentialFile,
    SecretContext::InboundAuth,
];

/// The engine's [`SecretStore`] for one vault node.
pub struct VaultSecrets {
    name: String,
    node: uuid::Uuid,
    conn: Arc<Mutex<Connection>>,
    /// `None` on a deployment whose `WHEEL_VAULT_KEY` is missing or unusable —
    /// a provisioning gap, reported as [`SecretError::NoKey`] rather than as an
    /// empty store.
    key: Option<VaultKey>,
}

impl VaultSecrets {
    pub fn new(
        name: impl Into<String>,
        node: uuid::Uuid,
        conn: Arc<Mutex<Connection>>,
        key: Option<VaultKey>,
    ) -> Self {
        Self {
            name: name.into(),
            node,
            conn,
            key,
        }
    }
}

impl SecretStore for VaultSecrets {
    fn name(&self) -> &str {
        &self.name
    }

    fn keys<'a>(&'a self) -> BoxFuture<'a, Result<Vec<String>, SecretError>> {
        Box::pin(async move {
            let conn = self.conn.lock().map_err(|_| SecretError::NoKey {
                store: self.name.clone(),
                reason: "the engine's database lock was poisoned".into(),
            })?;
            vault::list_keys(&conn, self.node).map_err(|e| SecretError::NoKey {
                store: self.name.clone(),
                reason: e.to_string(),
            })
        })
    }

    fn put<'a>(&'a self, key: &'a str, value: &'a str) -> BoxFuture<'a, Result<(), SecretError>> {
        Box::pin(async move {
            let vk = self.key.as_ref().ok_or_else(|| SecretError::NoKey {
                store: self.name.clone(),
                reason: "this deployment started without a usable WHEEL_VAULT_KEY".into(),
            })?;
            let conn = self.conn.lock().map_err(|_| SecretError::NoKey {
                store: self.name.clone(),
                reason: "the engine's database lock was poisoned".into(),
            })?;
            vault::put(&conn, vk, self.node, key, value).map_err(|e| SecretError::NoKey {
                store: self.name.clone(),
                reason: e.to_string(),
            })
        })
    }

    fn delete<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<bool, SecretError>> {
        Box::pin(async move {
            let conn = self.conn.lock().map_err(|_| SecretError::NoKey {
                store: self.name.clone(),
                reason: "the engine's database lock was poisoned".into(),
            })?;
            vault::delete(&conn, self.node, key).map_err(|e| SecretError::NoKey {
                store: self.name.clone(),
                reason: e.to_string(),
            })
        })
    }

    fn reveal<'a>(
        &'a self,
        key: &'a str,
        context: SecretContext,
    ) -> BoxFuture<'a, Result<Option<SecretValue>, SecretError>> {
        Box::pin(async move {
            // The context check comes FIRST, before the value is even located:
            // a forbidden context must not be able to learn whether a key
            // exists by the shape of the answer.
            if !PERMITTED.contains(&context) {
                return Err(SecretError::ContextForbidden {
                    store: self.name.clone(),
                    context,
                });
            }
            let vk = self.key.as_ref().ok_or_else(|| SecretError::NoKey {
                store: self.name.clone(),
                reason: "this deployment started without a usable WHEEL_VAULT_KEY".into(),
            })?;
            let conn = self.conn.lock().map_err(|_| SecretError::NoKey {
                store: self.name.clone(),
                reason: "the engine's database lock was poisoned".into(),
            })?;
            match vault::get(&conn, vk, self.node, key) {
                Ok(Some(v)) => Ok(Some(SecretValue::new(v))),
                Ok(None) => Ok(None),
                // A value that will not decrypt is UNDECRYPTABLE, not absent: a
                // rotated vault key must be distinguishable from an empty key.
                Err(_) => Err(SecretError::Undecryptable {
                    store: self.name.clone(),
                    key: key.to_string(),
                }),
            }
        })
    }

    fn expiry<'a>(
        &'a self,
        key: &'a str,
    ) -> BoxFuture<'a, Result<Option<wheel_board::Timestamp>, SecretError>> {
        Box::pin(async move {
            let conn = self.conn.lock().map_err(|_| SecretError::NoKey {
                store: self.name.clone(),
                reason: "the engine's database lock was poisoned".into(),
            })?;
            vault::expiry_of(&conn, self.node, key).map_err(|e| SecretError::NoKey {
                store: self.name.clone(),
                reason: e.to_string(),
            })
        })
    }
}

/// Every `vault` node on a board, as a [`SecretStore`].
pub struct Secrets {
    conn: Arc<Mutex<Connection>>,
    key: Option<VaultKey>,
}

impl Secrets {
    pub fn new(conn: Arc<Mutex<Connection>>, key: Option<VaultKey>) -> Self {
        Self { conn, key }
    }

    /// The store for one vault node, if `id` names one.
    pub fn get(&self, id: uuid::Uuid) -> Option<Arc<dyn SecretStore>> {
        let conn = self.conn.lock().ok()?;
        let node = crate::db::board::get(&conn, id).ok()??;
        if node.node_type() != wheel_board::NodeType::Vault {
            return None;
        }
        Some(Arc::new(VaultSecrets::new(
            node.name.to_string(),
            node.id,
            self.conn.clone(),
            self.key.clone(),
        )) as Arc<dyn SecretStore>)
    }

    /// Every vault on the board, by name.
    pub fn all(&self) -> Vec<Arc<dyn SecretStore>> {
        let Ok(conn) = self.conn.lock() else {
            return Vec::new();
        };
        let Ok(nodes) = crate::db::board::list(&conn) else {
            return Vec::new();
        };
        let ids: Vec<uuid::Uuid> = nodes
            .iter()
            .filter(|n| n.node_type() == wheel_board::NodeType::Vault)
            .map(|n| n.id)
            .collect();
        drop(conn);
        ids.into_iter().filter_map(|id| self.get(id)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wheel_board::{Node, NodeConfig, Position, VaultConfig};

    fn key() -> VaultKey {
        use base64::Engine;
        VaultKey::from_base64(&base64::engine::general_purpose::STANDARD.encode([7u8; 32])).unwrap()
    }

    fn state_with_vault() -> (Arc<Mutex<Connection>>, uuid::Uuid) {
        let s = crate::api::test_state();
        let conn = s.db.clone();
        let vault = Node::new(
            uuid::Uuid::new_v4(),
            "creds".parse().unwrap(),
            Position::default(),
            NodeConfig::Vault(VaultConfig { keys: vec![] }),
        );
        let id = vault.id;
        crate::db::board::create(&conn.lock().unwrap(), &vault).unwrap();
        (conn, id)
    }

    #[tokio::test]
    async fn a_secret_round_trips_and_lists_by_name_only() {
        let (conn, id) = state_with_vault();
        let store = VaultSecrets::new("creds", id, conn, Some(key()));
        store.put("TOKEN", "sk-ant-real").await.unwrap();
        assert_eq!(store.keys().await.unwrap(), ["TOKEN".to_string()]);
        let got = store
            .reveal("TOKEN", SecretContext::SpawnEnv)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.expose(), "sk-ant-real");
    }

    /// The whole point of the context parameter: an agent's read is not a
    /// context the store permits, so there is no `reveal` call that returns the
    /// value to one.
    #[tokio::test]
    async fn an_operator_context_is_refused_by_default() {
        let (conn, id) = state_with_vault();
        let store = VaultSecrets::new("creds", id, conn, Some(key()));
        store.put("TOKEN", "value").await.unwrap();
        let err = store
            .reveal("TOKEN", SecretContext::Operator)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            SecretError::ContextForbidden {
                context: SecretContext::Operator,
                ..
            }
        ));
    }

    /// A forbidden context must not be able to tell an existing key from a
    /// missing one: it is refused before the value is even located.
    #[tokio::test]
    async fn a_forbidden_context_cannot_enumerate_keys() {
        let (conn, id) = state_with_vault();
        let store = VaultSecrets::new("creds", id, conn, Some(key()));
        // No value stored at all.
        let err = store
            .reveal("NOPE", SecretContext::Operator)
            .await
            .unwrap_err();
        assert!(
            matches!(err, SecretError::ContextForbidden { .. }),
            "a forbidden context must not distinguish present from absent: {err:?}"
        );
    }

    #[tokio::test]
    async fn a_deployment_without_a_vault_key_reports_no_key_not_an_empty_store() {
        let (conn, id) = state_with_vault();
        let store = VaultSecrets::new("creds", id, conn, None);
        let err = store.put("K", "v").await.unwrap_err();
        assert!(matches!(err, SecretError::NoKey { .. }));
        let err = store
            .reveal("K", SecretContext::SpawnEnv)
            .await
            .unwrap_err();
        assert!(matches!(err, SecretError::NoKey { .. }));

        // Reading key NAMES, listing expiries and deleting do not touch the
        // ciphertext, so they work even on a deployment with no vault key: the
        // names of what a vault would hold are not themselves secret.
        assert!(store.keys().await.unwrap().is_empty());
        assert!(store.expiry("K").await.unwrap().is_none());
        assert!(!store.delete("K").await.unwrap());
    }

    /// Every permitted context can read a value; the store's `keys` lists names
    /// only, and `delete` reports whether anything was removed.
    #[tokio::test]
    async fn every_permitted_context_reveals_and_delete_reports() {
        let (conn, id) = state_with_vault();
        let store = VaultSecrets::new("creds", id, conn, Some(key()));
        store.put("K", "v").await.unwrap();
        for ctx in [
            SecretContext::SpawnEnv,
            SecretContext::CredentialFile,
            SecretContext::InboundAuth,
        ] {
            assert_eq!(store.reveal("K", ctx).await.unwrap().unwrap().expose(), "v");
        }
        // reveal of a missing key is None, not an error.
        assert!(store
            .reveal("missing", SecretContext::SpawnEnv)
            .await
            .unwrap()
            .is_none());
        assert!(store.delete("K").await.unwrap());
        assert!(
            !store.delete("K").await.unwrap(),
            "a second delete removes nothing"
        );
        // expiry is None unless one was stored.
        assert!(store.expiry("K").await.unwrap().is_none());
    }

    /// The board-level connector finds every vault, and a value that will not
    /// decrypt is UNDECRYPTABLE rather than absent.
    #[tokio::test]
    async fn a_rotated_key_is_undecryptable_not_absent() {
        use base64::Engine;
        let (conn, id) = state_with_vault();
        // Store under one key...
        let old =
            VaultKey::from_base64(&base64::engine::general_purpose::STANDARD.encode([9u8; 32]))
                .unwrap();
        vault::put(&conn.lock().unwrap(), &old, id, "K", "v").unwrap();
        // ...read under another: the value is present but will not decrypt.
        let store = VaultSecrets::new("creds", id, conn.clone(), Some(key()));
        let err = store
            .reveal("K", SecretContext::SpawnEnv)
            .await
            .unwrap_err();
        assert!(matches!(err, SecretError::Undecryptable { .. }), "{err:?}");

        // And the connector finds the vault.
        let secrets = Secrets::new(conn, Some(key()));
        assert_eq!(secrets.all().len(), 1);
        assert!(secrets.get(id).is_some());
        assert!(secrets.get(uuid::Uuid::new_v4()).is_none());
    }

    /// Two vaults on one board are two stores, and the connector lists both.
    #[tokio::test]
    async fn a_second_vault_is_its_own_store() {
        let (conn, id) = state_with_vault();
        let second = {
            let node = Node::new(
                uuid::Uuid::new_v4(),
                "spares".parse().unwrap(),
                Position::default(),
                NodeConfig::Vault(VaultConfig { keys: vec![] }),
            );
            let id = node.id;
            crate::db::board::create(&conn.lock().unwrap(), &node).unwrap();
            id
        };
        let a = VaultSecrets::new("creds", id, conn.clone(), Some(key()));
        let b = VaultSecrets::new("spares", second, conn.clone(), Some(key()));
        a.put("A", "one").await.unwrap();
        b.put("B", "two").await.unwrap();
        // Each store sees only its own key.
        assert_eq!(a.keys().await.unwrap(), ["A".to_string()]);
        assert_eq!(b.keys().await.unwrap(), ["B".to_string()]);

        let secrets = Secrets::new(conn, Some(key()));
        assert_eq!(secrets.all().len(), 2);
        assert!(secrets.get(second).is_some());
    }

    /// A vault's stored expiry round-trips through the store.
    #[tokio::test]
    async fn an_expiry_round_trips_through_the_store() {
        let (conn, id) = state_with_vault();
        let when = wheel_board::Timestamp::parse_rfc3339("2026-09-06T12:00:00Z").unwrap();
        vault::put_with_expiry(
            &conn.lock().unwrap(),
            &key(),
            id,
            "TOKEN",
            "tok",
            Some(when),
        )
        .unwrap();
        let store = VaultSecrets::new("creds", id, conn, Some(key()));
        assert_eq!(store.expiry("TOKEN").await.unwrap(), Some(when));
    }
}
