// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! `GET /v1/admin/limits`: the project-creation limits as the operator needs to watch them.

use crate::create_limits::{usage, Usage};
use crate::error::ApiResult;
use crate::routes::flags::Operator;
use crate::state::AppState;
use axum::extract::State;
use axum::Json;

/// The configured limits, creations on this host in the last hour, and how often the host-wide
/// limit has refused anyone. 404 to anyone but the operator, like the flag admin routes.
pub async fn admin_limits(
    State(state): State<AppState>,
    _operator: Operator,
) -> ApiResult<Json<Usage>> {
    Ok(Json(usage(&state.db, state.cfg.project_creates).await?))
}
