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

    // Feature flags (docs/plans/releases-and-flags.md §2.4, §2.4a). The API is the only writer.
    // Every push is a FULL replace of one layer at a generation from a counter that only grows; the
    // host keeps the newest and answers an older push `409 stale_generation`. The defaults stand in
    // for a runtime with no host: every push is applied and there is nothing to read back.

    /// `PUT /host/v1/flags`: the complete host-wide UI layer, at `generation`.
    async fn put_host_flags(
        &self,
        _settings: &BTreeMap<String, bool>,
        generation: i64,
    ) -> Result<Pushed> {
        Ok(Pushed::Applied(generation))
    }

    /// `PUT /host/v1/projects/:id/flags`: the project's complete UI layer, at `generation`. Only
    /// ever updates an existing project record, and never carries its secrets.
    async fn put_project_flags(
        &self,
        _project_id: &Uuid,
        _settings: &BTreeMap<String, bool>,
        generation: i64,
    ) -> Result<Pushed> {
        Ok(Pushed::Applied(generation))
    }

    /// `GET /host/v1/flags`: every layer the host holds, with its generation. `None` from a runtime
    /// that has no host to ask.
    async fn host_flags(&self) -> Result<Option<HostFlags>> {
        Ok(None)
    }

    /// `POST /host/v1/flags/apply`: restart through the drain — one project, or every engine.
    async fn apply_flags(&self, _project_id: Option<&Uuid>) -> Result<()> {
        Ok(())
    }
}

/// What the host did with a flag push.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pushed {
    /// It holds the layer at this generation (it echoed it; equal to or newer than the one sent).
    Applied(i64),
    /// It already holds a newer generation, `current`; this push was dropped.
    Stale { current: i64 },
    /// No such project on the host: it was deleted. Only a per-project push can answer this.
    Gone,
}

/// One flag layer as the host holds it. A layer it never received reads generation 0, empty.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
pub struct HostLayer {
    #[serde(default)]
    pub generation: i64,
    #[serde(default)]
    pub settings: BTreeMap<String, bool>,
}

/// `GET /host/v1/flags`: the host-wide layer, the host's env lock, and every project layer it holds.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct HostFlags {
    #[serde(default)]
    pub generation: i64,
    #[serde(default)]
    pub settings: BTreeMap<String, bool>,
    /// Flags the host's own `WHEEL_FLAGS` fixes. The host's lock governs every engine it spawns, so
    /// it counts toward "env-locked" alongside the API's.
    #[serde(default)]
    pub env_locked: BTreeMap<String, bool>,
    #[serde(default)]
    pub projects: BTreeMap<String, HostLayer>,
}

impl HostFlags {
    /// The host-wide layer as a [`HostLayer`].
    pub fn host_layer(&self) -> HostLayer {
        HostLayer {
            generation: self.generation,
            settings: self.settings.clone(),
        }
    }

    /// The highest generation the host holds for any layer.
    pub fn max_generation(&self) -> i64 {
        self.projects
            .values()
            .map(|l| l.generation)
            .fold(self.generation, i64::max)
    }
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
        assert_eq!(
            noop.put_host_flags(&layer, 1).await.unwrap(),
            Pushed::Applied(1)
        );
        assert_eq!(
            noop.put_project_flags(&id, &layer, 2).await.unwrap(),
            Pushed::Applied(2)
        );
        assert!(noop.host_flags().await.unwrap().is_none());
        noop.apply_flags(None).await.unwrap();
        noop.apply_flags(Some(&id)).await.unwrap();
        noop.provision(&id, &secrets).await.unwrap();
        assert_eq!(noop.status(&id).await.unwrap(), ProjectStatus::Running);
    }

    /// The host's `GET /host/v1/flags` body (plan §2.4a; `env_locked` is the host's `Settings`
    /// map). A shape mismatch would make the API's host view `None` and silently drop the host's
    /// env lock, so both the §2.4a body and the pre-§2.4a one must read.
    #[test]
    fn the_hosts_flags_body_reads_in_both_shapes() {
        let id = Uuid::new_v4().to_string();
        let full: HostFlags = serde_json::from_value(serde_json::json!({
            "generation": 7,
            "settings": {"trial": true},
            "env_locked": {"pinned": false},
            "projects": {id.clone(): {"generation": 9, "settings": {"trial": false}}},
        }))
        .unwrap();
        assert_eq!(full.generation, 7);
        assert_eq!(full.env_locked.get("pinned"), Some(&false));
        assert_eq!(full.projects[&id].generation, 9);
        assert_eq!(full.max_generation(), 9);
        assert_eq!(
            full.host_layer(),
            HostLayer {
                generation: 7,
                settings: BTreeMap::from([("trial".to_string(), true)]),
            }
        );

        let before: HostFlags = serde_json::from_value(serde_json::json!({
            "settings": {"trial": true},
            "env_locked": {"pinned": true},
        }))
        .unwrap();
        assert_eq!(
            before.generation, 0,
            "a layer never pushed reads generation 0"
        );
        assert!(before.projects.is_empty());
        assert!(before.env_locked.contains_key("pinned"));
    }
}
