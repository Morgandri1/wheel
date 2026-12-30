// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Flag routes (docs/plans/releases-and-flags.md §2.4, §2.5).
//!
//! Every write route answers **404** to anyone who may not write there — unauthenticated, a
//! non-operator, a member, a guest, a stranger — so neither route tells a caller it exists.

use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use crate::flags::{self, AuditEntry, FlagInfo, Served, HOST_TARGET};
use crate::models::Project;
use crate::orchestrator::HostFlags;
use crate::state::AppState;
use axum::extract::{FromRequestParts, Path, State};
use axum::http::request::Parts;
use axum::Json;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;
use wheel_core::flags::{Apply, Scope, Stage};

/// The deployment operator, or a 404.
///
/// Who that is: the user whose id equals `WHEEL_OPERATOR_USER_ID` **as an exact string** (jwks
/// subjects are not uuids, so it is never parsed), or the token-only owner `bootstrap_owner`
/// creates on an empty wheeld store. Nobody else — not the first user, not a project owner.
pub struct Operator(pub AuthUser);

impl FromRequestParts<AppState> for Operator {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let user = AuthUser::from_request_parts(parts, state)
            .await
            .map_err(|_| ApiError::NotFound)?;
        if is_operator(state, &user).await? {
            Ok(Operator(user))
        } else {
            Err(ApiError::NotFound)
        }
    }
}

/// The operator, allowed to WRITE host-wide flags: an [`Operator`] who, on a hosted deployment,
/// signed in interactively. An operator API token gets a 404 here, because operator tokens end up
/// in board vaults (wheel-on-wheel, bootstrap scripts) and a host-wide write reaches every tenant:
/// kill switches, experimental paths, drained restarts of every project (adversary, after task 32
/// E1). Reads stay token-capable.
///
/// wheeld's token-only owner keeps its token: it has no other way to sign in, and on a one-user
/// install the board's owner and the host's operator are the same person.
pub struct OperatorWrite(pub AuthUser);

impl FromRequestParts<AppState> for OperatorWrite {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let Operator(user) = Operator::from_request_parts(parts, state).await?;
        let by_token = matches!(
            user.credential(),
            crate::auth::Credential::ApiToken(_) | crate::auth::Credential::WsTicket
        );
        if by_token && !crate::auth::local::is_token_only_principal(&state.db, &user).await? {
            return Err(ApiError::NotFound);
        }
        Ok(OperatorWrite(user))
    }
}

async fn is_operator(state: &AppState, user: &AuthUser) -> ApiResult<bool> {
    if state.cfg.operator_user_id.as_deref() == Some(user.id()) {
        return Ok(true);
    }
    crate::auth::local::is_token_only_principal(&state.db, user).await
}

/// A project admin (the owner, or a member granted admin), or a 404. `AdminScope` answers a lower
/// tier 403; a flag route answers 404 to everyone below admin, as the operator route does.
pub struct ProjectAdmin {
    pub user: AuthUser,
    pub project: Project,
}

impl FromRequestParts<AppState> for ProjectAdmin {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let scope = crate::auth::ProjectScope::from_request_parts(parts, state)
            .await
            .map_err(|_| ApiError::NotFound)?;
        if scope.tier < crate::auth::Tier::Admin {
            return Err(ApiError::NotFound);
        }
        Ok(ProjectAdmin {
            user: scope.user,
            project: scope.project,
        })
    }
}

/// A write body. `enabled` must be present; `null` clears the setting.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetFlag {
    #[serde(deserialize_with = "present")]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub confirm_experimental: bool,
}

fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    Option::<bool>::deserialize(d)
}

#[derive(Debug, Serialize)]
pub struct WriteAnswer {
    pub flag: &'static str,
    pub enabled: Option<bool>,
    pub previous: Option<bool>,
    pub apply: Apply,
    /// `false`: stored, and pushed to the host on the next write or API start.
    pub pushed: bool,
}

/// `GET /v1/flags` — what the API and the web gate on right now.
pub async fn served(
    State(state): State<AppState>,
    _user: AuthUser,
) -> ApiResult<Json<serde_json::Value>> {
    let flags: Vec<Served> = state.flags().served(&state.db).await?;
    Ok(Json(serde_json::json!({ "flags": flags })))
}

#[derive(Debug, Serialize)]
pub struct AdminFlag {
    pub name: &'static str,
    pub stage: Stage,
    pub scope: Scope,
    pub apply: Apply,
    pub owner: &'static str,
    pub introduced_in: String,
    pub summary: &'static str,
    /// The host-wide UI setting as stored; `null` = unset.
    pub saved: Option<bool>,
    /// Registry default, then `saved`, then `WHEEL_FLAGS`.
    pub effective: bool,
    /// What this API process honours now, for API/web flags. `null` for engine-side flags: an
    /// engine reports its own running set on `GET /v1/engine`.
    pub running: Option<bool>,
    /// Fixed by `WHEEL_FLAGS` (this API's, or the host's), and read-only here.
    pub env_locked: bool,
    pub history: Vec<AuditEntry>,
}

/// `GET /v1/admin/flags`
pub async fn admin_list(
    State(state): State<AppState>,
    _op: Operator,
) -> ApiResult<Json<serde_json::Value>> {
    let registry = state.flags().registry();
    let saved = flags::load_host(&state.db).await?;
    let (effective, _) = registry.resolve(&saved, &BTreeMap::new());
    let running: BTreeMap<&str, bool> = state
        .flags()
        .served(&state.db)
        .await?
        .into_iter()
        .map(|s| (s.name, s.enabled))
        .collect();
    let view = flags::host_view(&state).await;
    let host_locked = |name: &str| {
        view.as_ref()
            .is_some_and(|v| v.env_locked.contains_key(name))
    };
    let mut out = Vec::new();
    for info in registry.flags() {
        out.push(AdminFlag {
            name: info.name,
            stage: info.stage,
            scope: info.scope,
            apply: info.apply,
            owner: info.owner,
            introduced_in: info.introduced_in.clone(),
            summary: info.summary,
            saved: saved.get(info.name).copied(),
            effective: effective.get(info.name).copied().unwrap_or(false),
            running: running.get(info.name).copied(),
            env_locked: registry.env_locked().contains_key(info.name) || host_locked(info.name),
            history: flags::history(&state.db, info.name, None).await?,
        });
    }
    Ok(Json(serde_json::json!({
        "flags": out,
        "pending_push": flags::is_pending(&state.db, HOST_TARGET).await?,
        "diverged": diverged(&state, HOST_TARGET, view.as_ref()).await?,
    })))
}

/// `PUT /v1/admin/flags/{name}`
pub async fn admin_set(
    State(state): State<AppState>,
    OperatorWrite(user): OperatorWrite,
    Path(name): Path<String>,
    Json(body): Json<SetFlag>,
) -> ApiResult<Json<WriteAnswer>> {
    let info =
        flags::check_host_write(&state, &name, body.enabled, body.confirm_experimental).await?;
    let written = flags::write_host(&state, user.id(), &info, body.enabled).await?;
    Ok(Json(answer(&info, body.enabled, written)))
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplyNow {
    pub project_id: Option<Uuid>,
}

/// `POST /v1/admin/flags/apply` — restart engines so saved `Restart` flags take effect: one project,
/// or a rolling restart of all. Drained by the host, so no turn is cut off.
pub async fn admin_apply(
    State(state): State<AppState>,
    _op: OperatorWrite,
    body: Option<Json<ApplyNow>>,
) -> ApiResult<Json<serde_json::Value>> {
    let project = body.and_then(|Json(b)| b.project_id);
    state
        .orch
        .apply_flags(project.as_ref())
        .await
        .map_err(apply_failed)?;
    Ok(Json(serde_json::json!({ "applied": true })))
}

#[derive(Debug, Serialize)]
pub struct ProjectFlag {
    pub name: &'static str,
    pub stage: Stage,
    pub apply: Apply,
    pub summary: &'static str,
    /// This project's setting; `null` = follows the deployment.
    pub saved: Option<bool>,
    /// What the deployment says before this project's setting.
    pub host_effective: bool,
    /// The host-wide setting is an explicit off, so an opt-in is refused.
    pub disabled_by_operator: bool,
    pub env_locked: bool,
    pub history: Vec<AuditEntry>,
}

/// `GET /v1/projects/{id}/flags` — the project-scoped flags its owner may set.
pub async fn project_list(
    State(state): State<AppState>,
    owner: ProjectAdmin,
) -> ApiResult<Json<serde_json::Value>> {
    let id = owner.project.id;
    let registry = state.flags().registry();
    let host = flags::load_host(&state.db).await?;
    let saved = flags::load_project(&state.db, &id).await?;
    let (host_effective, _) = registry.resolve(&host, &BTreeMap::new());
    let view = flags::host_view(&state).await;
    let host_locked = |name: &str| {
        view.as_ref()
            .is_some_and(|v| v.env_locked.contains_key(name))
    };
    let mut out = Vec::new();
    for info in registry
        .flags()
        .iter()
        .filter(|f| f.scope == Scope::Project)
    {
        out.push(ProjectFlag {
            name: info.name,
            stage: info.stage,
            apply: info.apply,
            summary: info.summary,
            saved: saved.get(info.name).copied(),
            host_effective: host_effective.get(info.name).copied().unwrap_or(false),
            disabled_by_operator: host.get(info.name) == Some(&false),
            env_locked: registry.env_locked().contains_key(info.name) || host_locked(info.name),
            history: flags::history(&state.db, info.name, Some(&id)).await?,
        });
    }
    let target = id.to_string();
    Ok(Json(serde_json::json!({
        "flags": out,
        "pending_push": flags::is_pending(&state.db, &target).await?,
        "diverged": diverged(&state, &target, view.as_ref()).await?,
    })))
}

/// `PUT /v1/projects/{id}/flags/{name}`
pub async fn project_set(
    State(state): State<AppState>,
    owner: ProjectAdmin,
    Path((_, name)): Path<(Uuid, String)>,
    Json(body): Json<SetFlag>,
) -> ApiResult<Json<WriteAnswer>> {
    if body.confirm_experimental {
        return Err(ApiError::BadRequest(
            "confirm_experimental applies to host-wide settings only".into(),
        ));
    }
    let info = flags::check_project_write(&state, &name, body.enabled).await?;
    let written = flags::write_project(
        &state,
        owner.user.id(),
        &owner.project.id,
        &info,
        body.enabled,
    )
    .await?;
    Ok(Json(answer(&info, body.enabled, written)))
}

/// `POST /v1/projects/{id}/flags/apply` — restart this project's engine, drained.
pub async fn project_apply(
    State(state): State<AppState>,
    owner: ProjectAdmin,
) -> ApiResult<Json<serde_json::Value>> {
    state
        .orch
        .apply_flags(Some(&owner.project.id))
        .await
        .map_err(apply_failed)?;
    Ok(Json(serde_json::json!({ "applied": true })))
}

/// `null`, or the host's copy of a layer that diverged from the store: both sides are shown so a
/// person can choose which to keep. `host_settings` is `null` if the host cannot be asked now, or
/// no longer holds that copy (`host_copy_changed`; keeping the host's is then refused).
async fn diverged(
    state: &AppState,
    target: &str,
    view: Option<&HostFlags>,
) -> ApiResult<serde_json::Value> {
    let Some(at) = flags::divergence(&state.db, target).await? else {
        return Ok(serde_json::Value::Null);
    };
    let held = view.and_then(|v| flags::held_layer(v, target));
    let same = held.as_ref().is_some_and(|h| h.generation == at);
    Ok(serde_json::json!({
        "host_generation": at,
        "host_settings": held.filter(|_| same).map(|h| h.settings),
        "host_copy_changed": view.is_some() && !same,
    }))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resolve {
    pub keep: flags::Keep,
    /// Host-wide only: lets `keep: "host"` adopt `true` for an `off`-stage flag, as a save needs.
    #[serde(default)]
    pub confirm_experimental: bool,
}

/// `POST /v1/admin/flags/resolve` — settle a host-wide layer that diverged from the host.
pub async fn admin_resolve(
    State(state): State<AppState>,
    OperatorWrite(user): OperatorWrite,
    Json(body): Json<Resolve>,
) -> ApiResult<Json<flags::Resolved>> {
    Ok(Json(
        flags::resolve(
            &state,
            user.id(),
            None,
            body.keep,
            body.confirm_experimental,
        )
        .await?,
    ))
}

/// `POST /v1/projects/{id}/flags/resolve` — settle this project's diverged layer.
pub async fn project_resolve(
    State(state): State<AppState>,
    owner: ProjectAdmin,
    Json(body): Json<Resolve>,
) -> ApiResult<Json<flags::Resolved>> {
    if body.confirm_experimental {
        return Err(ApiError::BadRequest(
            "confirm_experimental applies to host-wide settings only".into(),
        ));
    }
    Ok(Json(
        flags::resolve(
            &state,
            owner.user.id(),
            Some(&owner.project.id),
            body.keep,
            false,
        )
        .await?,
    ))
}

fn answer(info: &FlagInfo, enabled: Option<bool>, written: flags::Written) -> WriteAnswer {
    WriteAnswer {
        flag: info.name,
        enabled,
        previous: written.previous,
        apply: info.apply,
        pushed: written.pushed,
    }
}

fn apply_failed(e: anyhow::Error) -> ApiError {
    tracing::warn!(error = ?e, "flag apply-now failed at the host");
    ApiError::BadGateway("the host could not restart the engines")
}

/// Any other method on a flag route: 404, as for a caller who may not use it, rather than a 405
/// that would tell an anonymous caller the route exists.
pub async fn no_such_route() -> ApiError {
    ApiError::NotFound
}
