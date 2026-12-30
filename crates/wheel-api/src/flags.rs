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
use crate::orchestrator::{HostFlags, HostLayer, Pushed};
use crate::state::AppState;
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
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
    /// Background retries ([`retry_others`]) spawned and not yet finished.
    retries: Arc<AtomicUsize>,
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
            retries: Arc::new(AtomicUsize::new(0)),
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

/// One setting change, whole: the new value, its audit row and the layer's new generation commit
/// together or not at all, so a change can never stand unaudited or unmarked for the host.
/// Returns what the setting was. A write that changes nothing touches nothing. A layer that has
/// diverged from the host takes no ordinary writes until someone resolves it.
async fn save(
    db: &Db,
    actor: &str,
    project_id: Option<&Uuid>,
    info: &FlagInfo,
    value: Option<bool>,
) -> ApiResult<Option<bool>> {
    let pg = is_pg(db);
    let sql = layer_sql(project_id.is_some(), pg);
    let lock = if pg { " FOR UPDATE" } else { "" };
    // Locks the layer's row first on Postgres: one writer per layer at a time, and none while a
    // divergence is being marked or resolved.
    let layer_lock = format!("SELECT diverged_generation FROM flag_layers WHERE target = $1{lock}");
    let scope = if project_id.is_some() {
        "project"
    } else {
        "host"
    };
    let target = project_id.map_or_else(|| HOST_TARGET.to_string(), Uuid::to_string);

    let previous: Option<bool> = crate::db_dispatch!(db, pool => {
        let mut tx = pool.begin_with(begin_write(pg)).await?;
        let diverged: Option<Option<i64>> = sqlx::query_scalar(&layer_lock)
            .bind(&target)
            .fetch_optional(&mut *tx)
            .await?;
        if diverged.flatten().is_some() {
            return Err(diverged_error());
        }
        let previous: Option<bool> = match project_id {
            None => sqlx::query_scalar(&sql.read).bind(info.name).fetch_optional(&mut *tx).await?,
            Some(p) => sqlx::query_scalar(&sql.read)
                .bind(info.name)
                .bind(p)
                .fetch_optional(&mut *tx)
                .await?,
        };
        if previous != value {
            match (value, project_id) {
                (Some(on), None) => {
                    sqlx::query(&sql.upsert).bind(info.name).bind(on).bind(actor).execute(&mut *tx).await?;
                }
                (Some(on), Some(p)) => {
                    sqlx::query(&sql.upsert)
                        .bind(info.name)
                        .bind(on)
                        .bind(actor)
                        .bind(p)
                        .execute(&mut *tx)
                        .await?;
                }
                (None, None) => {
                    sqlx::query(sql.clear).bind(info.name).execute(&mut *tx).await?;
                }
                (None, Some(p)) => {
                    sqlx::query(sql.clear)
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
            let generation: Option<i64> =
                sqlx::query_scalar(BUMP).fetch_optional(&mut *tx).await?;
            let generation = generation.ok_or_else(counter_exhausted)?;
            sqlx::query(SET_LAYER_GENERATION)
                .bind(&target)
                .bind(generation)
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
//
// The ordering contract with the host is docs/plans/releases-and-flags.md §2.4a. Every change takes
// the next value of one counter that only grows; a push carries a layer's whole contents with its
// generation; the host keeps the newest and answers anything older `409 stale_generation`. A layer
// counts as pushed only once the host has echoed its generation or a newer one.

/// Take the next generation. Generations stay within 1..=2^53 so they are exact in JSON; the host
/// refuses anything outside that, so the counter refuses to pass it rather than wedge a layer.
const BUMP: &str = "UPDATE flag_counter SET value = value + 1 \
                    WHERE id = 1 AND value < 9007199254740992 RETURNING value";

/// The largest generation the contract allows (2^53).
const MAX_GENERATION: i64 = 1 << 53;

/// Give a layer its new generation, creating its row on the layer's first change. Never moves a
/// layer's generation backwards.
const SET_LAYER_GENERATION: &str = "INSERT INTO flag_layers (target, generation) VALUES ($1, $2) \
     ON CONFLICT (target) DO UPDATE SET generation = CASE \
     WHEN excluded.generation > flag_layers.generation THEN excluded.generation \
     ELSE flag_layers.generation END";

fn counter_exhausted() -> ApiError {
    ApiError::Internal(anyhow::anyhow!("flag generation counter exhausted"))
}

fn diverged_error() -> ApiError {
    ApiError::ConflictCode(
        "diverged",
        "the host holds newer flag settings than this store (was it restored from a backup?); \
         resolve that first by keeping the stored settings or the host's"
            .to_string(),
    )
}

/// `None` for the host-wide layer, else the project a layer belongs to.
fn project_of(target: &str) -> ApiResult<Option<Uuid>> {
    if target == HOST_TARGET {
        return Ok(None);
    }
    Uuid::parse_str(target)
        .map(Some)
        .map_err(|e| ApiError::Internal(anyhow::anyhow!("bad flag layer {target:?}: {e}")))
}

/// The statements that read and change one setting in a layer.
struct LayerSql {
    read: String,
    upsert: String,
    clear: &'static str,
}

fn layer_sql(project: bool, pg: bool) -> LayerSql {
    // Row-locks the existing setting on Postgres, so two writers to one flag serialise and each
    // audits the value it really replaced. SQLite has one writer at a time anyway.
    let lock = if pg { " FOR UPDATE" } else { "" };
    let now = if pg {
        "now()"
    } else {
        "strftime('%Y-%m-%dT%H:%M:%fZ', 'now')"
    };
    if project {
        LayerSql {
            read: format!(
                "SELECT enabled FROM flag_project_settings WHERE name = $1 AND project_id = $2{lock}"
            ),
            upsert: format!(
                "INSERT INTO flag_project_settings (name, enabled, updated_by, project_id) \
                 VALUES ($1, $2, $3, $4) ON CONFLICT (project_id, name) DO UPDATE SET \
                 enabled = excluded.enabled, updated_by = excluded.updated_by, updated_at = {now}"
            ),
            clear: "DELETE FROM flag_project_settings WHERE name = $1 AND project_id = $2",
        }
    } else {
        LayerSql {
            read: format!("SELECT enabled FROM flag_host_settings WHERE name = $1{lock}"),
            upsert: format!(
                "INSERT INTO flag_host_settings (name, enabled, updated_by) VALUES ($1, $2, $3) \
                 ON CONFLICT (name) DO UPDATE SET enabled = excluded.enabled, \
                 updated_by = excluded.updated_by, updated_at = {now}"
            ),
            clear: "DELETE FROM flag_host_settings WHERE name = $1",
        }
    }
}

/// SQLite: take the write lock at BEGIN. A deferred transaction that reads first and then writes
/// cannot wait for a concurrent writer (upgrading would deadlock), so it fails at once with
/// SQLITE_BUSY; IMMEDIATE waits under the busy timeout like any other write.
fn begin_write(pg: bool) -> &'static str {
    if pg {
        "BEGIN"
    } else {
        "BEGIN IMMEDIATE"
    }
}

fn is_pg(db: &Db) -> bool {
    matches!(db.dialect(), crate::db::Dialect::Postgres)
}

/// One layer's push state and contents, read in one transaction so the settings sent are exactly
/// the ones at `generation`.
struct Snapshot {
    generation: i64,
    pushed: i64,
    diverged: Option<i64>,
    /// The host was seen holding less than it acknowledged: send again even if `pushed` is current.
    resend: bool,
    settings: BTreeMap<String, bool>,
}

async fn snapshot(db: &Db, target: &str) -> ApiResult<Option<Snapshot>> {
    let project = project_of(target)?;
    let begin = if is_pg(db) {
        "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY"
    } else {
        "BEGIN"
    };
    let snap = crate::db_dispatch!(db, pool => {
        let mut tx = pool.begin_with(begin).await?;
        let row: Option<(i64, i64, Option<i64>, bool)> = sqlx::query_as(
            "SELECT generation, pushed_generation, diverged_generation, resend FROM flag_layers \
             WHERE target = $1",
        )
        .bind(target)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((generation, pushed, diverged, resend)) = row else {
            return Ok(None);
        };
        let rows: Vec<(String, bool)> = match project {
            None => sqlx::query_as("SELECT name, enabled FROM flag_host_settings")
                .fetch_all(&mut *tx)
                .await?,
            Some(p) => sqlx::query_as(
                "SELECT name, enabled FROM flag_project_settings WHERE project_id = $1",
            )
            .bind(p)
            .fetch_all(&mut *tx)
            .await?,
        };
        tx.commit().await?;
        Snapshot {
            generation,
            pushed,
            diverged,
            resend,
            settings: rows.into_iter().collect(),
        }
    });
    Ok(Some(snap))
}

/// Record that the host holds `generation`. Never moves backwards, so a late acknowledgement of an
/// older push cannot mark a newer change as delivered.
async fn record_held(db: &Db, target: &str, generation: i64) -> ApiResult<()> {
    crate::db_execute!(
        db,
        "UPDATE flag_layers SET pushed_generation = $2 \
         WHERE target = $1 AND pushed_generation < $2",
        target,
        generation
    )?;
    Ok(())
}

/// Record that the host acknowledged a push of `generation`. An acknowledgement at or past the mark
/// also settles a pending resend: the host holds the layer again. Only a push's own answer may do
/// that. A view may have been read before the host lost the layer, so it never settles one.
async fn record_pushed(db: &Db, target: &str, generation: i64) -> ApiResult<()> {
    record_held(db, target, generation).await?;
    crate::db_execute!(
        db,
        "UPDATE flag_layers SET resend = $3 \
         WHERE target = $1 AND resend AND pushed_generation <= $2",
        target,
        generation,
        false
    )?;
    Ok(())
}

/// The host was seen holding less of `target` than it acknowledged: it lost the layer. Pending again
/// until a push is acknowledged; the acknowledged mark itself stays where it is.
async fn mark_resend(db: &Db, target: &str) -> ApiResult<()> {
    crate::db_execute!(
        db,
        "UPDATE flag_layers SET resend = $2 WHERE target = $1",
        target,
        true
    )?;
    Ok(())
}

/// Move the counter past `at_least`, so the next change outranks anything the host holds.
async fn advance_counter(db: &Db, at_least: i64) -> ApiResult<()> {
    if (1..=MAX_GENERATION).contains(&at_least) {
        crate::db_execute!(
            db,
            "UPDATE flag_counter SET value = $1 WHERE id = 1 AND value < $1",
            at_least
        )?;
    }
    Ok(())
}

async fn project_exists(db: &Db, id: &Uuid) -> ApiResult<bool> {
    let row: Option<(i32,)> =
        crate::db_fetch_optional!(db, "SELECT 1 FROM projects WHERE id = $1", id)?;
    Ok(row.is_some())
}

/// Every layer this store has a row for.
async fn layer_targets(db: &Db) -> ApiResult<Vec<String>> {
    let rows: Vec<(String,)> =
        crate::db_fetch_all!(db, "SELECT target FROM flag_layers ORDER BY target")?;
    Ok(rows.into_iter().map(|(t,)| t).collect())
}

/// Every layer with a change the host has not acknowledged, for a reconcile with no host view. A
/// resend is marked only from a view, so it never arises there. A diverged layer is waiting for a
/// person instead.
async fn pending_targets(db: &Db) -> ApiResult<Vec<String>> {
    let rows: Vec<(String,)> = crate::db_fetch_all!(
        db,
        "SELECT target FROM flag_layers \
         WHERE pushed_generation < generation AND diverged_generation IS NULL \
         ORDER BY target"
    )?;
    Ok(rows.into_iter().map(|(t,)| t).collect())
}

/// Whether `target` still has a push waiting.
pub async fn is_pending(db: &Db, target: &str) -> ApiResult<bool> {
    let row: Option<(i64,)> = crate::db_fetch_optional!(
        db,
        "SELECT generation FROM flag_layers \
         WHERE target = $1 AND (pushed_generation < generation OR resend) \
           AND diverged_generation IS NULL",
        target
    )?;
    Ok(row.is_some())
}

/// The host generation `target` diverged at, if it has.
pub async fn divergence(db: &Db, target: &str) -> ApiResult<Option<i64>> {
    let row: Option<(Option<i64>,)> = crate::db_fetch_optional!(
        db,
        "SELECT diverged_generation FROM flag_layers WHERE target = $1",
        target
    )?;
    Ok(row.and_then(|(d,)| d))
}

/// The host's copy of one layer, from its view.
pub fn held_layer(view: &HostFlags, target: &str) -> Option<HostLayer> {
    if target == HOST_TARGET {
        Some(view.host_layer())
    } else {
        view.projects.get(target).cloned()
    }
}

/// Read the host's layers and move the counter past every generation it holds. Done before every
/// push, so a store restored from an old backup never pushes a generation the host already passed.
async fn read_view(state: &AppState) -> anyhow::Result<Option<HostFlags>> {
    let view = state.orch.host_flags().await?;
    if let Some(v) = &view {
        advance_counter(&state.db, v.max_generation()).await?;
    }
    Ok(view)
}

/// What one attempt at a layer came to.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    /// The host holds the layer's latest generation (or there is nothing to send).
    Done,
    /// Not delivered, and another attempt now would not help: the layer has diverged, or the host
    /// has no record for a project that still exists here.
    Waiting,
    /// Overtaken by a newer write or a stale answer; go round with a fresh view.
    Again,
}

/// One attempt at bringing the host's copy of `target` up to date. `view` is the host's layers, read
/// just before; `None` when there is no host to ask.
async fn step(state: &AppState, target: &str, view: Option<&HostFlags>) -> anyhow::Result<Step> {
    let db = &state.db;
    let project = project_of(target)?;
    let held = view.and_then(|v| held_layer(v, target));
    let Some(snap) = snapshot(db, target).await? else {
        // Never changed here, yet the host has generations for it: this store predates them.
        return match held {
            Some(h) if h.generation > 0 => {
                diverge(state, target, 0, &BTreeMap::new(), &h).await?;
                Ok(Step::Waiting)
            }
            _ => Ok(Step::Done),
        };
    };
    if let Some(at) = snap.diverged {
        // Already waiting for a person. If the host has moved further since, show them that.
        if let Some(h) = held.as_ref().filter(|h| h.generation > at) {
            diverge(state, target, snap.generation, &snap.settings, h).await?;
        }
        return Ok(Step::Waiting);
    }
    match &held {
        // The host has writes this store does not: a restore. Surface it; push nothing.
        Some(h) if h.generation > snap.generation => {
            diverge(state, target, snap.generation, &snap.settings, h).await?;
            return Ok(Step::Waiting);
        }
        // The same generation is only the same layer if the contents agree. They differ when a
        // restored store reissued a generation the host already holds (a write that landed before
        // the counter caught up with the host), so that is a restore too, never a delivery.
        Some(h) if h.generation == snap.generation => {
            if !differing(&snap.settings, &h.settings).is_empty() {
                diverge(state, target, snap.generation, &snap.settings, h).await?;
                return Ok(Step::Waiting);
            }
            record_held(db, target, h.generation).await?;
            // A pending resend waits for a push's own answer: this view may predate the loss.
            if !snap.resend {
                return Ok(Step::Done);
            }
        }
        // The host is behind: it lost data (a rebuilt volume, a re-provisioned record), or this
        // view is older than a push that has since landed. Either way send the layer; the host
        // takes it or answers that it holds it. The acknowledged mark is never moved back on a
        // view that may be stale; a host behind it is marked for a resend instead, so the layer
        // reads as pending, and is retried without a view, until a push is acknowledged.
        Some(h) => {
            if h.generation < snap.pushed {
                mark_resend(db, target).await?;
            }
        }
        // The host answered but has no record of this layer at all, after acknowledging some of it.
        None if view.is_some() && snap.pushed > 0 => mark_resend(db, target).await?,
        None => {}
    }
    let outcome = match project {
        None => {
            state
                .orch
                .put_host_flags(&snap.settings, snap.generation)
                .await?
        }
        Some(id) => {
            state
                .orch
                .put_project_flags(&id, &snap.settings, snap.generation)
                .await?
        }
    };
    match outcome {
        Pushed::Applied(echo) => {
            record_pushed(db, target, echo).await?;
            Ok(if is_pending(db, target).await? {
                Step::Again
            } else {
                Step::Done
            })
        }
        // The host holds something newer. Whether that is a later write of ours (then we are
        // done, or the next round sends our latest) or a restore, the next view tells.
        Pushed::Stale { .. } => Ok(Step::Again),
        Pushed::Gone => match project {
            Some(id) if project_exists(db, &id).await? => Ok(Step::Waiting),
            _ => {
                // The project is gone here too: nothing will ever hold this layer.
                crate::db_execute!(db, "DELETE FROM flag_layers WHERE target = $1", target)?;
                Ok(Step::Waiting)
            }
        },
    }
}

/// Mark `target` diverged from the host's copy `held`, audit each flag that differs as a
/// `system:restore` change (from the host's value to the store's), and log it as an error. Once
/// per host generation: a layer already marked at that generation or a newer one is left as it is.
async fn diverge(
    state: &AppState,
    target: &str,
    store_generation: i64,
    stored: &BTreeMap<String, bool>,
    held: &HostLayer,
) -> anyhow::Result<()> {
    let db = &state.db;
    let project = project_of(target)?;
    if let Some(id) = project {
        if !project_exists(db, &id).await? {
            return Ok(());
        }
    }
    let differing = differing(stored, &held.settings);
    let scope = if project.is_some() { "project" } else { "host" };
    let registry = state.flags().registry();
    let apply_of = |name: &str| {
        registry
            .find(name)
            .map_or("restart", |i| apply_str(i.apply))
    };
    let begin = begin_write(is_pg(db));
    let marked = crate::db_dispatch!(db, pool => {
        let mut tx = pool.begin_with(begin).await?;
        let marked = sqlx::query(
            "INSERT INTO flag_layers (target, generation, diverged_generation) VALUES ($1, 0, $2) \
             ON CONFLICT (target) DO UPDATE SET diverged_generation = excluded.diverged_generation \
             WHERE flag_layers.diverged_generation IS NULL \
             OR flag_layers.diverged_generation < excluded.diverged_generation",
        )
        .bind(target)
        .bind(held.generation)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if marked {
            for (name, store, host) in &differing {
                sqlx::query(
                    "INSERT INTO flag_audit (actor, scope, project_id, flag, from_value, to_value, apply) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7)",
                )
                .bind(RESTORE_ACTOR)
                .bind(scope)
                .bind(project)
                .bind(name)
                .bind(*host)
                .bind(*store)
                .bind(apply_of(name))
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        marked
    });
    if marked {
        tracing::error!(
            target_layer = target,
            host_generation = held.generation,
            store_generation,
            differing = differing.len(),
            "flag layer diverged: the host holds a newer generation than this store has \
             (restored from a backup?); nothing is pushed until someone keeps one side"
        );
    }
    Ok(())
}

/// The actor of the audit rows a detected restore writes.
pub const RESTORE_ACTOR: &str = "system:restore";

/// Each flag whose value differs between two layers: `(name, a's value, b's value)`.
fn differing(
    a: &BTreeMap<String, bool>,
    b: &BTreeMap<String, bool>,
) -> Vec<(String, Option<bool>, Option<bool>)> {
    let names: std::collections::BTreeSet<&String> = a.keys().chain(b.keys()).collect();
    names
        .into_iter()
        .filter_map(|n| {
            let (x, y) = (a.get(n).copied(), b.get(n).copied());
            (x != y).then(|| (n.clone(), x, y))
        })
        .collect()
}

/// Push `target`'s layer to the host. `true` once the host has acknowledged its latest generation.
///
/// Each round reads the host's view, then the layer and its generation together, and sends them.
/// A write that lands meanwhile, or a push that loses the race at the host, goes round again. A
/// failure leaves the layer pending for the next write, or the next boot, to retry.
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
        let view = read_view(state).await?;
        match step(state, target, view.as_ref()).await? {
            Step::Done => return Ok(true),
            Step::Waiting => return Ok(false),
            Step::Again => {}
        }
    }
    Ok(!is_pending(&state.db, target).await?)
}

/// Bring every layer up to date with the host. Run at boot and after each write. With a host to
/// ask, every layer either side holds is checked, so a restore on either side is noticed: a host
/// newer than the store diverges, a host behind it is pushed again.
pub async fn sync_all(state: &AppState) {
    if let Err(e) = sync_all_inner(state).await {
        tracing::warn!(error = ?e, "flag layers not reconciled with the host; will retry");
    }
}

async fn sync_all_inner(state: &AppState) -> anyhow::Result<()> {
    let view = read_view(state).await?;
    let mut targets: std::collections::BTreeSet<String> = match &view {
        None => pending_targets(&state.db).await?.into_iter().collect(),
        Some(v) => layer_targets(&state.db)
            .await?
            .into_iter()
            .chain(v.projects.keys().cloned())
            .chain([HOST_TARGET.to_string()])
            .collect(),
    };
    targets.retain(|t| project_of(t).is_ok());
    for target in targets {
        match step(state, &target, view.as_ref()).await {
            Ok(Step::Again) => {
                sync(state, &target).await;
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(target_layer = %target, error = ?e, "flag push did not complete; will retry")
            }
        }
    }
    Ok(())
}

// -------------------------------------------------------------------------------------- resolve

/// Which side a diverged layer keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Keep {
    /// Push the store's settings, overwriting the host's newer copy.
    Stored,
    /// Adopt the host's settings into the store.
    Host,
}

/// A host setting resolve did not adopt, and why.
#[derive(Debug, Serialize)]
pub struct Dropped {
    pub flag: String,
    pub reason: &'static str,
}

/// What resolving a diverged layer did.
#[derive(Debug, Serialize)]
pub struct Resolved {
    pub keep: Keep,
    /// The flags whose value the host and the store disagreed on.
    pub differing: Vec<String>,
    /// Keeping the host's: settings not adopted because an ordinary write could not set them
    /// today. The store's value is kept for each, and pushed over the host's.
    pub dropped: Vec<Dropped>,
    /// Whether the host already holds the result (see [`Written::pushed`]).
    pub pushed: bool,
}

/// Settle a diverged layer by keeping one side. Either way it is an ordinary, audited write at a
/// NEW generation from the advanced counter, so the host accepts it over the copy it holds.
/// `409 not_diverged` if there is nothing to settle.
pub async fn resolve(
    state: &AppState,
    actor: &str,
    project_id: Option<&Uuid>,
    keep: Keep,
    confirm_experimental: bool,
) -> ApiResult<Resolved> {
    let db = &state.db;
    let target = project_id.map_or_else(|| HOST_TARGET.to_string(), Uuid::to_string);
    // The host's copy, and the counter moved past it, before anything is decided.
    let view = read_view(state).await.map_err(|e| {
        tracing::warn!(error = ?e, "host flags unavailable while resolving a diverged layer");
        ApiError::BadGateway("the host cannot be reached to resolve this flag layer")
    })?;
    let held = view
        .as_ref()
        .and_then(|v| held_layer(v, &target))
        .unwrap_or_default();
    let registry = state.flags().registry();
    let apply_of = |name: &str| {
        registry
            .find(name)
            .map_or("restart", |i| apply_str(i.apply))
    };
    let pg = is_pg(db);
    let sql = layer_sql(project_id.is_some(), pg);
    let lock = if pg { " FOR UPDATE" } else { "" };
    let layer_lock = format!("SELECT diverged_generation FROM flag_layers WHERE target = $1{lock}");
    let scope = if project_id.is_some() {
        "project"
    } else {
        "host"
    };

    // Keeping the host's adopts a value only if an ordinary write could set it today, decided by
    // the very checks a write runs (check_host_write / check_project_write), so the two cannot
    // drift: unknown names, either env lock, an unconfirmed `off`-stage `true`, and for a project
    // the narrow form and the host-off cap (adversary; plans acc6bc1, b08ed28). The host's copy
    // came from earlier pushes, but the registry or a stage may have changed since. Decided before
    // the transaction, because the checks read the host.
    let mut verdicts: BTreeMap<String, Result<(), &'static str>> = BTreeMap::new();
    let locks = Locks::Seen(view.as_ref());
    if keep == Keep::Host {
        let stored_now = match project_id {
            None => load_host(db).await?,
            Some(p) => load_project(db, p).await?,
        };
        let names: std::collections::BTreeSet<String> = held
            .settings
            .keys()
            .chain(stored_now.keys())
            .cloned()
            .collect();
        for name in names {
            let value = held.settings.get(&name).copied();
            let checked = match project_id {
                None => check_host(state, &name, value, confirm_experimental, locks)
                    .await
                    .map(drop),
                Some(_) => check_project(state, &name, value, locks).await.map(drop),
            };
            let verdict = match checked {
                Ok(()) => Ok(()),
                Err(ApiError::ConflictCode(code, _)) => Err(code),
                Err(ApiError::BadRequest(_)) => Err("bad_request"),
                Err(other) => return Err(other),
            };
            verdicts.insert(name, verdict);
        }
    }
    // A name stored after the checks ran was not checked: keep the store's value for it.
    let adoptable = |name: &str, _value: Option<bool>| -> Result<(), &'static str> {
        verdicts
            .get(name)
            .copied()
            .unwrap_or(Err("changed_meanwhile"))
    };

    let (changes, dropped) = crate::db_dispatch!(db, pool => {
        let mut tx = pool.begin_with(begin_write(pg)).await?;
        let diverged: Option<Option<i64>> = sqlx::query_scalar(&layer_lock)
            .bind(&target)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(at) = diverged.flatten() else {
            return Err(ApiError::ConflictCode(
                "not_diverged",
                "this flag layer agrees with the host; there is nothing to resolve".to_string(),
            ));
        };
        // Keeping the host's adopts the copy the divergence showed, or nothing: if the host now
        // holds another (it lost the layer, or moved on), the person has not seen what they would
        // adopt.
        if keep == Keep::Host && held.generation != at {
            return Err(ApiError::ConflictCode(
                "host_copy_changed",
                "the host no longer holds the copy this layer diverged from; look again before \
                 keeping it"
                    .to_string(),
            ));
        }
        let rows: Vec<(String, bool)> = match project_id {
            None => sqlx::query_as("SELECT name, enabled FROM flag_host_settings")
                .fetch_all(&mut *tx)
                .await?,
            Some(p) => sqlx::query_as(
                "SELECT name, enabled FROM flag_project_settings WHERE project_id = $1",
            )
            .bind(p)
            .fetch_all(&mut *tx)
            .await?,
        };
        let stored: BTreeMap<String, bool> = rows.into_iter().collect();
        // Each flag the two sides disagree on: (name, from, to, written to the store?). Keeping
        // the store's sends its values over the host's; keeping the host's adopts each value only
        // if an ordinary write could set it today, else keeps the store's and says why.
        let mut changes: Vec<(String, Option<bool>, Option<bool>, bool)> = Vec::new();
        let mut dropped: Vec<Dropped> = Vec::new();
        for (name, store_value, host_value) in differing(&stored, &held.settings) {
            match keep {
                Keep::Stored => changes.push((name, host_value, store_value, false)),
                Keep::Host => match adoptable(&name, host_value) {
                    Ok(()) => changes.push((name, store_value, host_value, true)),
                    Err(reason) => {
                        tracing::warn!(
                            target_layer = %target,
                            flag = %name,
                            reason,
                            "host's flag setting not adopted; the stored setting is kept"
                        );
                        dropped.push(Dropped { flag: name.clone(), reason });
                        changes.push((name, host_value, store_value, false));
                    }
                },
            }
        }
        for (name, from, to, write) in &changes {
            if *write {
                match (*to, project_id) {
                    (Some(on), None) => {
                        sqlx::query(&sql.upsert).bind(name).bind(on).bind(actor).execute(&mut *tx).await?;
                    }
                    (Some(on), Some(p)) => {
                        sqlx::query(&sql.upsert)
                            .bind(name)
                            .bind(on)
                            .bind(actor)
                            .bind(p)
                            .execute(&mut *tx)
                            .await?;
                    }
                    (None, None) => {
                        sqlx::query(sql.clear).bind(name).execute(&mut *tx).await?;
                    }
                    (None, Some(p)) => {
                        sqlx::query(sql.clear).bind(name).bind(p).execute(&mut *tx).await?;
                    }
                }
            }
            sqlx::query(
                "INSERT INTO flag_audit (actor, scope, project_id, flag, from_value, to_value, apply) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
            )
            .bind(actor)
            .bind(scope)
            .bind(project_id.copied())
            .bind(name)
            .bind(*from)
            .bind(*to)
            .bind(apply_of(name))
            .execute(&mut *tx)
            .await?;
        }
        let generation: Option<i64> = sqlx::query_scalar(BUMP).fetch_optional(&mut *tx).await?;
        let generation = generation.ok_or_else(counter_exhausted)?;
        sqlx::query(SET_LAYER_GENERATION)
            .bind(&target)
            .bind(generation)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE flag_layers SET diverged_generation = NULL WHERE target = $1")
            .bind(&target)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        (changes, dropped)
    });
    tracing::info!(
        actor,
        target_layer = %target,
        keep = ?keep,
        differing = changes.len(),
        dropped = dropped.len(),
        "diverged flag layer resolved"
    );
    if project_id.is_none() {
        state.flags().invalidate();
    }
    let pushed = sync(state, &target).await;
    Ok(Resolved {
        keep,
        differing: changes.into_iter().map(|(n, _, _, _)| n).collect(),
        dropped,
        pushed,
    })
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
    struct Running(Arc<AtomicUsize>);
    impl Drop for Running {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }
    let running = Arc::clone(&state.flags().retries);
    running.fetch_add(1, Ordering::SeqCst);
    let running = Running(running);
    let state = state.clone();
    tokio::spawn(async move {
        let _running = running;
        sync_all(&state).await
    });
}

/// Returns once no background retry this process spawned is still running, so what the host
/// has seen is final for every write made before the call. For tests only: it polls, which no
/// production path may (contract §2e).
#[doc(hidden)]
pub async fn retries_settled(state: &AppState) {
    while state.flags().retries.load(Ordering::SeqCst) > 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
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
    check_host(state, name, value, confirmed, Locks::AskHost).await
}

/// Where a check learns the host's env lock: ask it now, or a view the caller already read.
#[derive(Clone, Copy)]
enum Locks<'a> {
    AskHost,
    /// Resolve's own read of the host. Asking again could fail where the first read succeeded, and
    /// a failed ask counts as "not locked", which would let a host-locked value be adopted.
    Seen(Option<&'a HostFlags>),
}

async fn is_locked(state: &AppState, name: &str, locks: Locks<'_>) -> bool {
    match locks {
        Locks::AskHost => env_locked(state, name).await,
        Locks::Seen(view) => {
            state.flags().registry().env_locked().contains_key(name)
                || view.is_some_and(|h| h.env_locked.contains_key(name))
        }
    }
}

async fn check_host(
    state: &AppState,
    name: &str,
    value: Option<bool>,
    confirmed: bool,
    locks: Locks<'_>,
) -> ApiResult<FlagInfo> {
    let info = state
        .flags()
        .registry()
        .find(name)
        .cloned()
        .ok_or_else(|| ApiError::BadRequest(format!("unknown flag {name:?}")))?;
    if is_locked(state, name, locks).await {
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
    check_project(state, name, value, Locks::AskHost).await
}

async fn check_project(
    state: &AppState,
    name: &str,
    value: Option<bool>,
    locks: Locks<'_>,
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
    if is_locked(state, name, locks).await {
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
    host_view(state)
        .await
        .is_some_and(|h| h.env_locked.contains_key(name))
}

/// The host's view of every flag layer, or `None` if there is no host or it cannot say. Best
/// effort, for display and the env-lock check; a push reads it strictly instead.
pub async fn host_view(state: &AppState) -> Option<HostFlags> {
    match state.orch.host_flags().await {
        Ok(view) => view,
        Err(e) => {
            tracing::debug!(error = ?e, "host flags unavailable; using this process's view only");
            None
        }
    }
}
