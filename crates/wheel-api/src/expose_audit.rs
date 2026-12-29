// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The audit of every change to a vault wire's `expose` (task 31, plan §4).
//!
//! The engine records each change durably, with the actor the API stamped on the request, and serves
//! them after a cursor at `GET /v1/wires/expose-events?since=`. The API pulls rather than listens:
//! the upgrade's migration writes its events when nobody is connected, so a websocket would miss
//! them. Pulls run after anything that can change a wire, after a project starts, at boot for every
//! running project, and before the audit is read. Recording is idempotent, so two replicas pulling
//! at once cost a little duplicated work and nothing else.

use crate::db::Db;
use crate::error::ApiResult;
use crate::state::AppState;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The engine route, server-to-server only: never reachable through the generic proxy.
pub const ENGINE_PATH: &str = "v1/wires/expose-events";
/// Who the pull says it is. A read, so the engine attributes nothing to it.
const PULL_ACTOR: &str = "system:audit";

/// One change, as the engine reports it. `reason` stays text: the engine may add reasons (it is
/// about to add `removed`), and an audit must record what it is told rather than refuse it.
#[derive(Debug, Clone, Deserialize)]
pub struct EngineEvent {
    pub id: i64,
    pub from: Uuid,
    pub to: Uuid,
    pub expose: bool,
    pub reason: String,
    pub actor: String,
    #[serde(default)]
    pub tier: Option<String>,
    pub at: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EnginePage {
    pub events: Vec<EngineEvent>,
    pub last_id: i64,
}

/// What a pull did, for tests and logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pulled {
    pub recorded: u64,
    pub last_id: i64,
    pub restored: bool,
}

async fn fetch(state: &AppState, project: &Uuid, since: i64) -> anyhow::Result<EnginePage> {
    let url = format!(
        "{}/{ENGINE_PATH}?since={since}",
        state.engine_base_url(project)
    );
    let resp = state
        .http
        .get(url)
        .bearer_auth(state.cfg.host_secret.expose())
        .header(crate::http::actor::ACTOR_ID, PULL_ACTOR)
        .header(crate::http::actor::ACTOR_TIER, "admin")
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        anyhow::bail!("engine answered {status} to the expose-events pull");
    }
    Ok(resp.json::<EnginePage>().await?)
}

async fn cursor(db: &Db, project: &Uuid) -> ApiResult<i64> {
    let row: Option<(i64,)> = crate::db_fetch_optional!(
        db,
        "SELECT last_id FROM wire_expose_cursors WHERE project_id = $1",
        project.to_string()
    )?;
    Ok(row.map(|(id,)| id).unwrap_or(0))
}

async fn record(db: &Db, project: &Uuid, event: &EngineEvent) -> ApiResult<u64> {
    Ok(crate::db_execute!(
        db,
        "INSERT INTO wire_expose_audit \
           (project_id, event_id, at, from_id, to_id, expose, reason, actor, tier, recorded_ms) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
         ON CONFLICT DO NOTHING",
        project.to_string(),
        event.id,
        event.at.clone(),
        event.from.to_string(),
        event.to.to_string(),
        event.expose,
        event.reason.clone(),
        event.actor.clone(),
        event.tier.clone(),
        chrono::Utc::now().timestamp_millis()
    )?)
}

async fn advance(db: &Db, project: &Uuid, last_id: i64, restored: bool) -> ApiResult<()> {
    crate::db_execute!(
        db,
        "INSERT INTO wire_expose_cursors (project_id, last_id) VALUES ($1, 0) \
         ON CONFLICT (project_id) DO NOTHING",
        project.to_string()
    )?;
    if restored {
        crate::db_execute!(
            db,
            "UPDATE wire_expose_cursors SET last_id = $2 WHERE project_id = $1",
            project.to_string(),
            last_id
        )?;
    } else {
        crate::db_execute!(
            db,
            "UPDATE wire_expose_cursors SET last_id = $2 WHERE project_id = $1 AND last_id < $2",
            project.to_string(),
            last_id
        )?;
    }
    Ok(())
}

/// Pull every event after this project's cursor into the audit.
///
/// An engine whose `last_id` is below the cursor has had its database restored from before it: the
/// pull starts again from the beginning, records only events it has not seen (by identity, see the
/// migration), and says so at error, because an audit that silently re-synced would hide the restore.
pub async fn pull(state: &AppState, project: &Uuid) -> anyhow::Result<Pulled> {
    let since = cursor(&state.db, project).await?;
    let mut page = fetch(state, project, since).await?;
    let restored = page.last_id < since;
    if restored {
        tracing::error!(
            project_id = %project,
            audit_cursor = since,
            engine_last_id = page.last_id,
            "the engine's expose log is behind the audit: its database was restored; re-reading it from the start"
        );
        page = fetch(state, project, 0).await?;
    }
    let mut recorded = 0;
    for event in &page.events {
        recorded += record(&state.db, project, event).await?;
    }
    advance(&state.db, project, page.last_id, restored).await?;
    Ok(Pulled {
        recorded,
        last_id: page.last_id,
        restored,
    })
}

/// Pull in the background; a failure is logged and the next trigger catches up.
pub fn pull_soon(state: &AppState, project: Uuid) {
    let state = state.clone();
    tokio::spawn(async move {
        if let Err(e) = pull(&state, &project).await {
            tracing::warn!(project_id = %project, error = %e, "expose audit pull failed; the next one catches up");
        }
    });
}

/// Whether a proxied request may have changed a wire's `expose`, directly or by removing it.
pub fn may_change_exposure<S: AsRef<str>>(method: &axum::http::Method, segments: &[S]) -> bool {
    use axum::http::Method;
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return false;
    }
    matches!(
        segments
            .iter()
            .map(AsRef::as_ref)
            .collect::<Vec<&str>>()
            .as_slice(),
        ["v1", "wires", ..] | ["v1", "nodes", ..]
    )
}

/// At boot: catch up every project the store believes is running.
pub async fn pull_running(state: &AppState) {
    let rows: Result<Vec<(String,)>, sqlx::Error> = crate::db_fetch_all!(
        &state.db,
        "SELECT CAST(id AS TEXT) FROM projects WHERE status = 'running'"
    );
    match rows {
        Ok(rows) => {
            for id in rows.into_iter().filter_map(|(id,)| id.parse::<Uuid>().ok()) {
                if let Err(e) = pull(state, &id).await {
                    tracing::warn!(project_id = %id, error = %e, "expose audit pull at boot failed");
                }
            }
        }
        Err(e) => {
            tracing::warn!(error = ?e, "could not list running projects for the expose audit")
        }
    }
}

/// One recorded change, as the audit route answers it.
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Entry {
    pub event_id: i64,
    pub at: String,
    #[sqlx(rename = "from_id")]
    pub from: String,
    #[sqlx(rename = "to_id")]
    pub to: String,
    pub expose: bool,
    pub reason: String,
    pub actor: String,
    pub tier: Option<String>,
}

pub async fn list(db: &Db, project: &Uuid, limit: i64) -> ApiResult<Vec<Entry>> {
    Ok(crate::db_fetch_all!(
        db,
        "SELECT event_id, at, from_id, to_id, expose, reason, actor, tier \
           FROM wire_expose_audit WHERE project_id = $1 \
          ORDER BY recorded_ms DESC, event_id DESC LIMIT $2",
        project.to_string(),
        limit
    )?)
}

#[cfg(test)]
mod tests {
    use super::may_change_exposure;
    use axum::http::Method;

    fn segs(path: &str) -> Vec<String> {
        path.split('/').map(str::to_string).collect()
    }

    #[test]
    fn only_wire_and_node_mutations_trigger_a_pull() {
        assert!(may_change_exposure(&Method::POST, &segs("v1/wires")));
        assert!(may_change_exposure(&Method::DELETE, &segs("v1/wires")));
        assert!(may_change_exposure(&Method::DELETE, &segs("v1/nodes/abc")));
        assert!(may_change_exposure(&Method::PATCH, &segs("v1/nodes/abc")));
        assert!(!may_change_exposure(&Method::GET, &segs("v1/wires")));
        assert!(!may_change_exposure(
            &Method::POST,
            &segs("v1/agents/a/send")
        ));
        assert!(!may_change_exposure(&Method::POST, &segs("v1/wiresx")));
    }
}
