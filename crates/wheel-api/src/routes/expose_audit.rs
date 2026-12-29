// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! `GET /v1/projects/{id}/audit/expose`: who made which vault wire readable by an agent, and when.

use crate::error::ApiResult;
use crate::expose_audit::{list, pull, Entry};
use crate::routes::flags::ProjectAdmin;
use crate::state::AppState;
use axum::extract::{Query, State};
use axum::Json;
use serde::Deserialize;

const DEFAULT_LIMIT: i64 = 100;
const MAX_LIMIT: i64 = 1000;

#[derive(Debug, Deserialize)]
pub struct Page {
    #[serde(default)]
    limit: Option<i64>,
}

/// Newest first. Project admin only (404 below, as for the flag routes). Pulls from the engine
/// first, so the answer includes a change made a moment ago; an engine that can't be reached still
/// leaves the recorded audit readable.
pub async fn project_audit(
    State(state): State<AppState>,
    admin: ProjectAdmin,
    Query(page): Query<Page>,
) -> ApiResult<Json<serde_json::Value>> {
    let project = admin.project.id;
    let fresh = match pull(&state, &project).await {
        Ok(_) => true,
        Err(e) => {
            tracing::warn!(project_id = %project, error = %e, "expose audit read without a fresh pull");
            false
        }
    };
    let limit = page.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let events: Vec<Entry> = list(&state.db, &project, limit).await?;
    Ok(Json(serde_json::json!({"events": events, "fresh": fresh})))
}
