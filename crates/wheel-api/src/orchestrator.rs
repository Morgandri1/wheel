// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Container lifecycle, behind a trait.
//!
//! The trait exists because *where* this code runs is still being decided: originally the API
//! mounted the docker socket itself, but with the API running as N stateless replicas the socket
//! moves to a single host service and the API drives it over HTTP. Both shapes satisfy this
//! interface, so the routes are written against the trait and neither ruling forces a rewrite.

use crate::crypto::Secret;
use crate::models::ProjectStatus;
use anyhow::Result;
use async_trait::async_trait;
use std::collections::BTreeMap;
use uuid::Uuid;

pub struct EngineSecrets {
    pub engine_secret: Secret,
    pub vault_key: Secret,
}

#[async_trait]
pub trait Orchestrator: Send + Sync {
    /// Create the volume and container for a project if they do not already exist. Idempotent.
    async fn provision(&self, project_id: &Uuid, secrets: &EngineSecrets) -> Result<()>;
    async fn start(&self, project_id: &Uuid) -> Result<()>;
    async fn stop(&self, project_id: &Uuid) -> Result<()>;
    async fn restart(&self, project_id: &Uuid) -> Result<()>;
    /// Remove container *and* volume. Idempotent.
    async fn destroy(&self, project_id: &Uuid) -> Result<()>;
    /// Observed status, from the runtime rather than from our database.
    async fn status(&self, project_id: &Uuid) -> Result<ProjectStatus>;

    /// Is the sandbox host reachable and serving?
    ///
    /// Liveness of the host itself rather than of any project, for a deploy gate: the host has no
    /// public domain, so nothing outside this API can ask it directly.
    async fn host_alive(&self) -> Result<()>;

    // Feature flags (docs/plans/releases-and-flags.md §2.4). The API is the only writer; every
    // write is a FULL replace, so a retried or reordered push converges on whatever it carries.
    // The defaults do nothing, for a runtime with no host behind it.

    /// `PUT /host/v1/flags`: the complete host-wide UI layer.
    async fn put_host_flags(&self, _settings: &BTreeMap<String, bool>) -> Result<()> {
        Ok(())
    }

    /// `PUT /host/v1/projects/:id` carrying `flags`: the project's complete UI layer. The host's
    /// PUT is create-or-update, so the project's record travels with it, as `provision` sends it.
    async fn put_project_flags(
        &self,
        _project_id: &Uuid,
        _secrets: &EngineSecrets,
        _capabilities: &crate::models::Capabilities,
        _flags: &BTreeMap<String, bool>,
    ) -> Result<()> {
        Ok(())
    }

    /// `GET /host/v1/flags`. `None` from a runtime that has no host to ask.
    async fn host_flags(&self) -> Result<Option<HostFlags>> {
        Ok(None)
    }

    /// `POST /host/v1/flags/apply`: restart through the drain — one project, or every engine.
    async fn apply_flags(&self, _project_id: Option<&Uuid>) -> Result<()> {
        Ok(())
    }
}

/// The host's own view of the host-wide flag layer.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct HostFlags {
    /// What the host has stored, which is what the API last pushed.
    #[serde(default)]
    pub settings: BTreeMap<String, bool>,
    /// Flags the host's own `WHEEL_FLAGS` fixes. The host's lock governs every engine it spawns, so
    /// it counts toward "env-locked" alongside the API's.
    #[serde(default)]
    pub env_locked: Vec<String>,
}

/// A refusal the caller can act on, as opposed to a failure they cannot.
///
/// Most host errors are ours to fix and read as `internal`. This one is not: the machine is out of
/// disk, the host says so precisely, and flattening that into "an unexpected error occurred" is how
/// a full volume cost us an afternoon. Carried through `anyhow` so the trait stays simple; the
/// route recovers it with `downcast_ref`.
#[derive(Debug, thiserror::Error)]
pub enum HostRefusal {
    #[error("the host has no room to start a project")]
    OutOfDisk,
}

pub mod host;

/// Used in tests, where no host service is running.
pub struct NoopOrchestrator;

#[async_trait]
impl Orchestrator for NoopOrchestrator {
    async fn host_alive(&self) -> Result<()> {
        Ok(())
    }
    async fn provision(&self, _: &Uuid, _: &EngineSecrets) -> Result<()> {
        Ok(())
    }
    async fn start(&self, _: &Uuid) -> Result<()> {
        Ok(())
    }
    async fn stop(&self, _: &Uuid) -> Result<()> {
        Ok(())
    }
    async fn restart(&self, _: &Uuid) -> Result<()> {
        Ok(())
    }
    async fn destroy(&self, _: &Uuid) -> Result<()> {
        Ok(())
    }
    /// It stands in for a host on which everything works. Reporting `stopped` after a start it just
    /// accepted would make it a fake of a broken host instead.
    async fn status(&self, _: &Uuid) -> Result<ProjectStatus> {
        Ok(ProjectStatus::Running)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A runtime with no host (tests, and anything built on `NoopOrchestrator`) accepts every flag
    /// call and has no host-side lock to report, so writes on it stand and never wait on a push.
    #[tokio::test]
    async fn without_a_host_flag_calls_succeed_and_report_no_host_state() {
        let noop = NoopOrchestrator;
        let id = Uuid::new_v4();
        let secrets = EngineSecrets {
            engine_secret: crate::crypto::Secret::new("e"),
            vault_key: crate::crypto::Secret::new("v"),
        };
        let layer = BTreeMap::from([("trial".to_string(), true)]);
        noop.put_host_flags(&layer).await.unwrap();
        noop.put_project_flags(&id, &secrets, &Default::default(), &layer)
            .await
            .unwrap();
        assert!(noop.host_flags().await.unwrap().is_none());
        noop.apply_flags(None).await.unwrap();
        noop.apply_flags(Some(&id)).await.unwrap();
        noop.provision(&id, &secrets).await.unwrap();
        assert_eq!(noop.status(&id).await.unwrap(), ProjectStatus::Running);
    }
}
