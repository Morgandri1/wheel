// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Feature flags in the API (docs/plans/releases-and-flags.md §2.3–§2.5, §4).
//!
//! The API stores the two UI layers (host-wide and per-project), audits every change, pushes each
//! layer to the host as a full replace, and resolves the flags the API and the web gate on.
//! Parsing and resolution are wheel-core's, called here and never copied. wheel-core keeps the
//! registry generic; [`Registry`] erases the type so state and routes carry no type parameter and
//! tests can drive a fixture registry while production's is still empty.
//!
//! None of this is a security boundary: the host re-checks names, the narrow form and the
//! host-off cap itself when it resolves. Validation here is so a user is told no, not trusted.

use crate::config::Config;
use crate::db::Db;
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::OnceCell;
use uuid::Uuid;
use wheel_core::flags::{self as core, Apply, EnvFlags, FlagDef, FlagKey, Scope, Stage};

/// The stated kill-switch latency for `Live` flags (plan §2.3a): a write taken by one replica
/// reaches every other within this, because each re-reads the store no less often.
pub const LIVE_TTL_MAX: Duration = Duration::from_secs(5);

/// The pending-push target for the host-wide layer. Project layers use the project id.
pub const HOST_TARGET: &str = "host";

/// How many audit entries are shown beside a flag.
const HISTORY: i64 = 20;

// ------------------------------------------------------------------------------------- registry

/// One registry entry, as the API reasons about it.
#[derive(Clone, Debug, Serialize)]
pub struct FlagInfo {
    pub name: &'static str,
    pub stage: Stage,
    pub scope: Scope,
    pub apply: Apply,
    pub owner: &'static str,
    pub introduced_in: String,
    pub summary: &'static str,
}

impl FlagInfo {
    /// Gated in the API or the web, so this process is the one that honours it.
    pub fn api_side(&self) -> bool {
        matches!(self.owner, "api" | "web")
    }

    /// The narrow form a project owner may write (plan §2.4): a project-scoped flag, and only an
    /// opt-in to `beta` or an opt-out of `on`. `None` clears, which is always allowed.
    pub fn project_may_set(&self, value: Option<bool>) -> bool {
        match value {
            None => true,
            Some(on) => {
                self.scope == Scope::Project
                    && matches!((self.stage, on), (Stage::Beta, true) | (Stage::On, false))
            }
        }
    }
}

/// A registry with its flag type erased.
pub trait Registry: Send + Sync {
    fn flags(&self) -> &[FlagInfo];

    /// What this process's `WHEEL_FLAGS` fixes, by name.
    fn env_locked(&self) -> &BTreeMap<&'static str, bool>;

    /// Every flag, decided by wheel-core from the stored layers and this process's env, with the
    /// warnings resolution produced (stale or out-of-form stored settings).
    fn resolve(
        &self,
        host: &BTreeMap<String, bool>,
        project: &BTreeMap<String, bool>,
    ) -> (BTreeMap<&'static str, bool>, Vec<String>);

    fn find(&self, name: &str) -> Option<&FlagInfo> {
        self.flags().iter().find(|f| f.name == name)
    }
}

struct Typed<F: FlagKey> {
    defs: &'static [FlagDef<F>],
    env: EnvFlags<F>,
    infos: Vec<FlagInfo>,
    locked: BTreeMap<&'static str, bool>,
}

impl<F: FlagKey + Send + Sync> Registry for Typed<F> {
    fn flags(&self) -> &[FlagInfo] {
        &self.infos
    }

    fn env_locked(&self) -> &BTreeMap<&'static str, bool> {
        &self.locked
    }

    fn resolve(
        &self,
        host: &BTreeMap<String, bool>,
        project: &BTreeMap<String, bool>,
    ) -> (BTreeMap<&'static str, bool>, Vec<String>) {
        let r = core::resolve(self.defs, host, project, &self.env);
        let decided = self
            .defs
            .iter()
            .map(|d| (d.flag.name(), r.flags.enabled(d.flag)))
            .collect();
        (decided, r.warnings)
    }
}

/// Erase `defs`, with this process's parsed `WHEEL_FLAGS` for it.
pub fn registry<F: FlagKey + Send + Sync>(
    defs: &'static [FlagDef<F>],
    env: EnvFlags<F>,
) -> Arc<dyn Registry> {
    let infos = defs
        .iter()
        .map(|d| FlagInfo {
            name: d.flag.name(),
            stage: d.stage,
            scope: d.scope,
            apply: d.apply,
            owner: d.owner,
            introduced_in: d.introduced_in.to_string(),
            summary: d.summary,
        })
        .collect();
    let locked = env
        .overrides
        .iter()
        .map(|(f, on)| (f.name(), *on))
        .collect();
    Arc::new(Typed {
        defs,
        env,
        infos,
        locked,
    })
}

// -------------------------------------------------------------------------------------- runtime

/// What the API serves for one flag: wheel-core's `FlagState` shape, so Web's generated type fits.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Served {
    pub name: &'static str,
    pub stage: Stage,
    pub enabled: bool,
    pub introduced_in: String,
    pub scope: Scope,
    pub apply: Apply,
    pub summary: &'static str,
}

/// One stored UI layer: flag name → setting.
type Layer = Arc<BTreeMap<String, bool>>;

/// The flags runtime one API replica holds.
pub struct Flags {
    registry: Arc<dyn Registry>,
    ttl: Duration,
    /// The host-wide layer as last read, and when. Re-read once older than `ttl`.
    cache: Mutex<Option<(Instant, Layer)>>,
    /// The host-wide layer as this process first read it: what `Restart` flags it gates run with
    /// until it restarts.
    startup: OnceCell<Arc<BTreeMap<String, bool>>>,
}

impl Flags {
    /// # Panics
    /// If `ttl` exceeds [`LIVE_TTL_MAX`]: that bound is the stated kill-switch latency.
    pub fn new(registry: Arc<dyn Registry>, ttl: Duration) -> Self {
        assert!(
            ttl <= LIVE_TTL_MAX,
            "a Live flag TTL may not exceed {LIVE_TTL_MAX:?}"
        );
        Flags {
            registry,
            ttl,
            cache: Mutex::new(None),
            startup: OnceCell::new(),
        }
    }

    /// This binary's registry, with the `WHEEL_FLAGS` `cfg` parsed at startup.
    pub fn production(cfg: &Config) -> Self {
        Self::new(
            registry(core::REGISTRY, cfg.flags_env.clone()),
            LIVE_TTL_MAX,
        )
    }

    pub fn registry(&self) -> &dyn Registry {
        self.registry.as_ref()
    }

    /// Drop the cached host-wide layer, so the next read is fresh. Only this replica's: every
    /// other one catches up within the TTL, which is the documented latency.
    pub fn invalidate(&self) {
        *self.cache.lock().expect("flag cache") = None;
    }

    /// The host-wide layer, at most `ttl` old.
    pub async fn current_host(&self, db: &Db) -> ApiResult<Arc<BTreeMap<String, bool>>> {
        if let Some((at, layer)) = self.cache.lock().expect("flag cache").as_ref() {
            if at.elapsed() < self.ttl {
                return Ok(layer.clone());
            }
        }
        let layer = Arc::new(load_host(db).await?);
        *self.cache.lock().expect("flag cache") = Some((Instant::now(), layer.clone()));
        Ok(layer)
    }

    /// The host-wide layer as this process first read it. `boot` reads it eagerly; a process that
    /// did not (a test harness) reads it on first use.
    pub async fn startup_host(&self, db: &Db) -> ApiResult<Arc<BTreeMap<String, bool>>> {
        self.startup
            .get_or_try_init(|| async { load_host(db).await.map(Arc::new) })
            .await
            .cloned()
    }

    /// What the API honours now, for API- and web-gated flags only: a `Live` flag from the store
    /// (at most `ttl` old), a `Restart` flag as of this process's start.
    pub async fn served(&self, db: &Db) -> ApiResult<Vec<Served>> {
        let empty = BTreeMap::new();
        let (live, _) = self
            .registry
            .resolve(&*self.current_host(db).await?, &empty);
        let (at_start, _) = self
            .registry
            .resolve(&*self.startup_host(db).await?, &empty);
        Ok(self
            .registry
            .flags()
            .iter()
            .filter(|f| f.api_side())
            .map(|f| {
                let decided = match f.apply {
                    Apply::Live => &live,
                    Apply::Restart => &at_start,
                };
                Served {
                    name: f.name,
                    stage: f.stage,
                    enabled: decided.get(f.name).copied().unwrap_or(false),
                    introduced_in: f.introduced_in.clone(),
                    scope: f.scope,
                    apply: f.apply,
                    summary: f.summary,
                }
            })
            .collect())
    }

    /// The one-line startup record of the resolved set: names only, `+name`/`-name`, sorted.
    pub fn startup_line(&self, host: &BTreeMap<String, bool>) -> String {
        let (decided, _) = self.registry.resolve(host, &BTreeMap::new());
        decided
            .iter()
            .map(|(name, on)| format!("{}{name}", if *on { '+' } else { '-' }))
            .collect::<Vec<_>>()
            .join(",")
    }
}

// ---------------------------------------------------------------------------------------- store

/// The stored host-wide layer.
pub async fn load_host(db: &Db) -> ApiResult<BTreeMap<String, bool>> {
    let rows: Vec<(String, bool)> =
        crate::db_fetch_all!(db, "SELECT name, enabled FROM flag_host_settings")?;
    Ok(rows.into_iter().collect())
}

/// A project's stored layer.
pub async fn load_project(db: &Db, project_id: &Uuid) -> ApiResult<BTreeMap<String, bool>> {
    let rows: Vec<(String, bool)> = crate::db_fetch_all!(
        db,
        "SELECT name, enabled FROM flag_project_settings WHERE project_id = $1",
        project_id
    )?;
    Ok(rows.into_iter().collect())
}

// ---------------------------------------------------------------------------------------- save

/// One setting change, whole: the new value, its audit row and the pending-push mark commit
/// together or not at all, so a change can never stand unaudited or unmarked for the host.
/// Returns what the setting was. A write that changes nothing touches nothing.
async fn save(
    db: &Db,
    actor: &str,
    project_id: Option<&Uuid>,
    info: &FlagInfo,
    value: Option<bool>,
) -> ApiResult<Option<bool>> {
    let pg = matches!(db.dialect(), crate::db::Dialect::Postgres);
    // Row-locks the existing setting on Postgres, so two writers to one flag serialise and each
    // audits the value it really replaced. SQLite has one writer at a time anyway.
    let lock = if pg { " FOR UPDATE" } else { "" };
    // SQLite: take the write lock at BEGIN. A deferred transaction that reads first and then writes
    // cannot wait for a concurrent writer (upgrading would deadlock), so it fails at once with
    // SQLITE_BUSY; IMMEDIATE waits under the busy timeout like any other write.
    let begin = if pg { "BEGIN" } else { "BEGIN IMMEDIATE" };
    let now = if pg {
        "now()"
    } else {
        "strftime('%Y-%m-%dT%H:%M:%fZ', 'now')"
    };
    let (read, upsert, clear) = match project_id {
        None => (
            format!("SELECT enabled FROM flag_host_settings WHERE name = $1{lock}"),
            format!(
                "INSERT INTO flag_host_settings (name, enabled, updated_by) VALUES ($1, $2, $3) \
                 ON CONFLICT (name) DO UPDATE SET enabled = excluded.enabled, \
                 updated_by = excluded.updated_by, updated_at = {now}"
            ),
            "DELETE FROM flag_host_settings WHERE name = $1".to_string(),
        ),
        Some(_) => (
            format!(
                "SELECT enabled FROM flag_project_settings WHERE name = $1 AND project_id = $2{lock}"
            ),
            format!(
                "INSERT INTO flag_project_settings (name, enabled, updated_by, project_id) \
                 VALUES ($1, $2, $3, $4) ON CONFLICT (project_id, name) DO UPDATE SET \
                 enabled = excluded.enabled, updated_by = excluded.updated_by, updated_at = {now}"
            ),
            "DELETE FROM flag_project_settings WHERE name = $1 AND project_id = $2".to_string(),
        ),
    };
    let scope = if project_id.is_some() {
        "project"
    } else {
        "host"
    };
    let target = project_id.map_or_else(|| HOST_TARGET.to_string(), Uuid::to_string);

    let previous: Option<bool> = crate::db_dispatch!(db, pool => {
        let mut tx = pool.begin_with(begin).await?;
        let previous: Option<bool> = match project_id {
            None => sqlx::query_scalar(&read).bind(info.name).fetch_optional(&mut *tx).await?,
            Some(p) => sqlx::query_scalar(&read)
                .bind(info.name)
                .bind(p)
                .fetch_optional(&mut *tx)
                .await?,
        };
        if previous != value {
            match (value, project_id) {
                (Some(on), None) => {
                    sqlx::query(&upsert).bind(info.name).bind(on).bind(actor).execute(&mut *tx).await?;
                }
                (Some(on), Some(p)) => {
                    sqlx::query(&upsert)
                        .bind(info.name)
                        .bind(on)
                        .bind(actor)
                        .bind(p)
                        .execute(&mut *tx)
                        .await?;
                }
                (None, None) => {
                    sqlx::query(&clear).bind(info.name).execute(&mut *tx).await?;
                }
                (None, Some(p)) => {
                    sqlx::query(&clear)
                        .bind(info.name)
                        .bind(p)
                        .execute(&mut *tx)
                        .await?;
                }
            }
            sqlx::query(
                "INSERT INTO flag_audit (actor, scope, project_id, flag, from_value, to_value, apply) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
            )
            .bind(actor)
            .bind(scope)
            .bind(project_id.copied())
            .bind(info.name)
            .bind(previous)
            .bind(value)
            .bind(apply_str(info.apply))
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO flag_push_pending (target, generation) VALUES ($1, 1) \
                 ON CONFLICT (target) DO UPDATE SET generation = flag_push_pending.generation + 1",
            )
            .bind(&target)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        previous
    });
    if previous != value {
        tracing::info!(
            actor,
            scope,
            project = ?project_id,
            flag = info.name,
            from = ?previous,
            to = ?value,
            apply = apply_str(info.apply),
            "flag setting changed"
        );
    }
    Ok(previous)
}

/// One audited change. `from`/`to` are `null` for "unset".
#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct AuditEntry {
    pub ts: chrono::DateTime<chrono::Utc>,
    pub actor: String,
    pub scope: String,
    pub project_id: Option<Uuid>,
    pub flag: String,
    #[sqlx(rename = "from_value")]
    pub from: Option<bool>,
    #[sqlx(rename = "to_value")]
    pub to: Option<bool>,
    pub apply: String,
}

fn apply_str(apply: Apply) -> &'static str {
    match apply {
        Apply::Restart => "restart",
        Apply::Live => "live",
    }
}

/// The most recent changes to one flag, newest first: host-wide, or one project's.
pub async fn history(db: &Db, flag: &str, project_id: Option<&Uuid>) -> ApiResult<Vec<AuditEntry>> {
    let rows = match project_id {
        None => crate::db_fetch_all!(
            db,
            "SELECT ts, actor, scope, project_id, flag, from_value, to_value, apply \
             FROM flag_audit WHERE flag = $1 AND scope = 'host' ORDER BY id DESC LIMIT $2",
            flag,
            HISTORY
        )?,
        Some(p) => crate::db_fetch_all!(
            db,
            "SELECT ts, actor, scope, project_id, flag, from_value, to_value, apply \
             FROM flag_audit WHERE flag = $1 AND scope = 'project' AND project_id = $2 \
             ORDER BY id DESC LIMIT $3",
            flag,
            p,
            HISTORY
        )?,
    };
    Ok(rows)
}

// ----------------------------------------------------------------------------------------- push

async fn pending_generation(db: &Db, target: &str) -> ApiResult<Option<i64>> {
    let row: Option<(i64,)> = crate::db_fetch_optional!(
        db,
        "SELECT generation FROM flag_push_pending WHERE target = $1",
        target
    )?;
    Ok(row.map(|(g,)| g))
}

/// Clear `target` only if nothing was written since `generation` was read.
async fn clear_if_unchanged(db: &Db, target: &str, generation: i64) -> ApiResult<bool> {
    let n = crate::db_execute!(
        db,
        "DELETE FROM flag_push_pending WHERE target = $1 AND generation = $2",
        target,
        generation
    )?;
    Ok(n == 1)
}

/// Every target still waiting to reach the host.
async fn pending_targets(db: &Db) -> ApiResult<Vec<String>> {
    let rows: Vec<(String,)> =
        crate::db_fetch_all!(db, "SELECT target FROM flag_push_pending ORDER BY target")?;
    Ok(rows.into_iter().map(|(t,)| t).collect())
}

/// Push `target`'s current layer to the host. `true` once the host holds the latest.
///
/// Reads the generation, pushes the layer as it stands, and clears the marker only if the
/// generation is unchanged. A write that landed meanwhile is pushed by going round again, so two
/// replicas whose pushes reach the host in the wrong order still leave it on the latest state.
/// A failure leaves the marker for the next write, or the next boot, to retry.
pub async fn sync(state: &AppState, target: &str) -> bool {
    match sync_inner(state, target).await {
        Ok(done) => done,
        Err(e) => {
            tracing::warn!(target_layer = target, error = ?e, "flag push did not complete; will retry");
            false
        }
    }
}

async fn sync_inner(state: &AppState, target: &str) -> anyhow::Result<bool> {
    for _ in 0..3 {
        let Some(generation) = pending_generation(&state.db, target).await? else {
            return Ok(true);
        };
        if target == HOST_TARGET {
            let layer = load_host(&state.db).await?;
            state.orch.put_host_flags(&layer).await?;
        } else {
            let project_id = Uuid::parse_str(target)?;
            let Some(capabilities) = project_capabilities(&state.db, &project_id).await? else {
                // Gone, and its sandbox with it: nothing left to tell the host.
                crate::db_execute!(
                    &state.db,
                    "DELETE FROM flag_push_pending WHERE target = $1",
                    target
                )?;
                return Ok(true);
            };
            let secrets = crate::routes::projects::load_secrets(state, &project_id).await?;
            let layer = load_project(&state.db, &project_id).await?;
            state
                .orch
                .put_project_flags(&project_id, &secrets, &capabilities, &layer)
                .await?;
        }
        if clear_if_unchanged(&state.db, target, generation).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The project's current capabilities, or `None` if it no longer exists. A malformed blob fails
/// closed, as `models::Project` reads it.
async fn project_capabilities(
    db: &Db,
    project_id: &Uuid,
) -> ApiResult<Option<crate::models::Capabilities>> {
    let row: Option<(serde_json::Value,)> = crate::db_fetch_optional!(
        db,
        "SELECT capabilities FROM projects WHERE id = $1",
        project_id
    )?;
    Ok(row.map(|(c,)| serde_json::from_value(c).unwrap_or_default()))
}

/// Retry every push still pending. Run at boot and after each write.
pub async fn sync_all(state: &AppState) {
    match pending_targets(&state.db).await {
        Ok(targets) => {
            for target in targets {
                sync(state, &target).await;
            }
        }
        Err(e) => tracing::warn!(error = ?e, "could not list pending flag pushes"),
    }
}

/// Whether `target` still has a push waiting.
pub async fn is_pending(db: &Db, target: &str) -> ApiResult<bool> {
    Ok(pending_generation(db, target).await?.is_some())
}

// ---------------------------------------------------------------------------------------- write

/// What a write did.
#[derive(Debug, Serialize)]
pub struct Written {
    pub previous: Option<bool>,
    /// Whether the host already holds this change. `false` means it is stored and will be pushed
    /// on the next write or boot; the write itself stands either way.
    pub pushed: bool,
}

/// Save a host-wide setting, audit it, and push the layer to the host.
pub async fn write_host(
    state: &AppState,
    actor: &str,
    info: &FlagInfo,
    value: Option<bool>,
) -> ApiResult<Written> {
    let previous = save(&state.db, actor, None, info, value).await?;
    if previous != value {
        state.flags().invalidate();
    }
    let pushed = sync(state, HOST_TARGET).await;
    retry_others(state);
    Ok(Written { previous, pushed })
}

/// Save a project setting, audit it, and push the project's layer to the host.
pub async fn write_project(
    state: &AppState,
    actor: &str,
    project_id: &Uuid,
    info: &FlagInfo,
    value: Option<bool>,
) -> ApiResult<Written> {
    let previous = save(&state.db, actor, Some(project_id), info, value).await?;
    let target = project_id.to_string();
    let pushed = sync(state, &target).await;
    retry_others(state);
    Ok(Written { previous, pushed })
}

/// "Retry on the next write": anything an earlier write left pending, in the background so it
/// does not hold this response.
fn retry_others(state: &AppState) {
    let state = state.clone();
    tokio::spawn(async move { sync_all(&state).await });
}

/// The validation every host-wide write gets, beyond the operator check: the name is real, it is
/// not fixed by env (this process's, or the host's when it can be asked), and turning an `off`
/// flag on was confirmed as experimental.
pub async fn check_host_write(
    state: &AppState,
    name: &str,
    value: Option<bool>,
    confirmed: bool,
) -> ApiResult<FlagInfo> {
    let info = state
        .flags()
        .registry()
        .find(name)
        .cloned()
        .ok_or_else(|| ApiError::BadRequest(format!("unknown flag {name:?}")))?;
    if env_locked(state, name).await {
        return Err(ApiError::ConflictCode(
            "env_locked",
            format!("flag {name:?} is set by deployment config (WHEEL_FLAGS) and cannot be changed here"),
        ));
    }
    if value == Some(true) && info.stage == Stage::Off && !confirmed {
        return Err(ApiError::ConflictCode(
            "experimental_unconfirmed",
            format!(
                "flag {name:?} is experimental (stage off); resend with \"confirm_experimental\": true"
            ),
        ));
    }
    Ok(info)
}

/// The validation a project write gets: the name is real, the setting is in the narrow form, the
/// flag is not env-locked, and an opt-in is not against an explicit host-wide off.
pub async fn check_project_write(
    state: &AppState,
    name: &str,
    value: Option<bool>,
) -> ApiResult<FlagInfo> {
    let info = state
        .flags()
        .registry()
        .find(name)
        .cloned()
        .ok_or_else(|| ApiError::BadRequest(format!("unknown flag {name:?}")))?;
    if !info.project_may_set(value) {
        return Err(ApiError::BadRequest(format!(
            "flag {name:?}: a project may only opt in to a beta flag or out of an on flag, \
             and only for a project-scoped one"
        )));
    }
    if env_locked(state, name).await {
        return Err(ApiError::ConflictCode(
            "env_locked",
            format!("flag {name:?} is set by deployment config (WHEEL_FLAGS) and cannot be changed here"),
        ));
    }
    if value == Some(true) && load_host(&state.db).await?.get(name) == Some(&false) {
        return Err(ApiError::ConflictCode(
            "disabled_by_operator",
            format!("flag {name:?} is turned off for this deployment by its operator"),
        ));
    }
    Ok(info)
}

/// Fixed by `WHEEL_FLAGS`: this process's, or the host's. The host's is best effort — if it cannot
/// be asked, only this process's counts, and the host still applies its own lock at resolve.
pub async fn env_locked(state: &AppState, name: &str) -> bool {
    if state.flags().registry().env_locked().contains_key(name) {
        return true;
    }
    host_env_locked(state).await.iter().any(|n| n == name)
}

/// The host's env-locked names, or none if it cannot say.
pub async fn host_env_locked(state: &AppState) -> Vec<String> {
    match state.orch.host_flags().await {
        Ok(Some(h)) => h.env_locked,
        Ok(None) => Vec::new(),
        Err(e) => {
            tracing::debug!(error = ?e, "host flags unavailable; using this process's env lock only");
            Vec::new()
        }
    }
}
