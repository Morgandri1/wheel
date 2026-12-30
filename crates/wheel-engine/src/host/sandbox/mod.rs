// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The `Sandbox` abstraction.
//!
//! Two backends satisfy it — `docker` (local dev, any VM with a daemon) and `process` (production
//! on Railway, where there is no docker daemon). Nothing above the host knows which is in use;
//! that is the whole point of the trait, and it is why the API can be deployed unchanged against
//! either.

pub mod docker;
pub mod external;
pub mod process;

use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Stopped,
    Starting,
    Running,
    Error,
}

/// Secrets for one project's engine. Held only in memory and in the host's own store — they are
/// never returned by any host endpoint.
#[derive(Clone)]
pub struct Secrets {
    pub engine_secret: String,
    pub vault_key: String,
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secrets(<redacted>)")
    }
}

/// Whether someone asked for a start (the host's start or restart route) or nobody did (a
/// reconcile, a boot): only the first retries a held migration (plan U4). It travels with the
/// call and is never kept aside, so a start that returns early leaves nothing behind for the
/// next one (adversary U4-L3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    Asked,
    Reconcile,
}

#[async_trait]
pub trait Sandbox: Send + Sync {
    /// Create-or-update the sandbox for a project. Idempotent.
    async fn provision(&self, id: &Uuid, secrets: &Secrets) -> Result<()>;
    /// Start, blocking until the engine reports healthy or the timeout elapses.
    async fn start(&self, id: &Uuid, secrets: &Secrets) -> Result<()>;
    async fn stop(&self, id: &Uuid) -> Result<()>;
    async fn restart(&self, id: &Uuid, secrets: &Secrets) -> Result<()>;
    /// Stop and destroy the sandbox and its data. Idempotent.
    async fn destroy(&self, id: &Uuid) -> Result<()>;
    async fn status(&self, id: &Uuid) -> Result<Status>;
    /// Base URL of this project's engine control plane, for the host's proxy.
    fn engine_base(&self, id: &Uuid) -> String;
    /// Why the project is being kept from starting, if something is (plan U4's migration
    /// back-off), for its status.
    async fn held_back(&self, _id: &Uuid) -> Option<String> {
        None
    }
    /// [`Self::start`], saying whether someone asked for it. A backend with no migration to
    /// hold back has no use for that.
    async fn start_as(&self, id: &Uuid, secrets: &Secrets, _how: Start) -> Result<()> {
        self.start(id, secrets).await
    }
    /// [`Self::restart`], saying whether someone asked for it.
    async fn restart_as(&self, id: &Uuid, secrets: &Secrets, _how: Start) -> Result<()> {
        self.restart(id, secrets).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Secrets` is carried through provisioning and lands in `tracing` spans by accident sooner or
    /// later. Its `Debug` must never render the values.
    #[test]
    fn debugging_secrets_never_prints_them() {
        let s = Secrets {
            engine_secret: "engine-secret-plaintext".into(),
            vault_key: "vault-key-plaintext".into(),
        };
        let rendered = format!("{s:?} {:?}", Some(s.clone()));
        assert!(!rendered.contains("plaintext"), "leaked: {rendered}");
    }

    /// The wire form of status is part of the host API, so a rename would silently break the API's
    /// deserialiser rather than fail a build.
    #[test]
    fn status_serialises_as_the_documented_lowercase_words() {
        for (s, want) in [
            (Status::Stopped, "\"stopped\""),
            (Status::Starting, "\"starting\""),
            (Status::Running, "\"running\""),
            (Status::Error, "\"error\""),
        ] {
            assert_eq!(serde_json::to_string(&s).unwrap(), want);
            assert_eq!(serde_json::from_str::<Status>(want).unwrap(), s);
        }
    }
}
