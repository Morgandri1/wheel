// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Project-creation limits, checked inside the create transaction.
//!
//! Every create permanently uses a uid block on the host, deleted projects included, so the live
//! project cap alone does not bound it: create, delete, repeat. These count creations from a ledger
//! that deleting a project does not touch, per account (hour and day) and for the whole host (hour).
//! The check and the insert share one transaction that holds the database's write lock (SQLite) or a
//! transaction-scoped advisory lock (Postgres), so concurrent creates cannot overshoot any limit.

use crate::config::CreateLimits;
use crate::db::Db;
use crate::error::{ApiError, ApiResult};

pub(crate) const HOUR_MS: i64 = 60 * 60 * 1000;
pub(crate) const DAY_MS: i64 = 24 * HOUR_MS;
/// Serialises every create on Postgres. Creates are rare, and the host-wide limit is a property of
/// all of them together, so one lock is the honest granularity.
pub(crate) const PG_LOCK_KEY: i64 = 0x7768_6565_6c63_7231;
const HOST_SCOPE: &str = "host_hour";

/// How the create transaction is opened.
pub fn begin(db: &Db) -> &'static str {
    match db.dialect() {
        crate::db::Dialect::Postgres => "BEGIN",
        _ => "BEGIN IMMEDIATE",
    }
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Which limit refused a create, and when the next slot frees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    Live,
    Account { retry_after_secs: u64 },
    Host { retry_after_secs: u64 },
}

/// Whether an account whose first creation was at `first_ms` (`None`: it has never created one) is
/// still new at `now`, and so under the new-account hourly limit. New for exactly its first day.
pub fn is_new_account(first_ms: Option<i64>, now: i64) -> bool {
    first_ms.is_none_or(|first| now - first < DAY_MS)
}

/// The hourly limit that applies to an account, new or established.
pub fn hourly_limit(limits: &CreateLimits, new: bool) -> u32 {
    if new {
        limits.new_account_hour.min(limits.per_account_hour)
    } else {
        limits.per_account_hour
    }
}

/// When the oldest creation that still counts against a full window leaves it. `nth_oldest` is the
/// creation whose expiry brings the count back under the limit.
pub(crate) fn retry_after(nth_oldest: i64, window_ms: i64, now: i64) -> u64 {
    let ms = (nth_oldest + window_ms - now).max(0);
    (ms as u64).div_ceil(1000).max(1)
}

macro_rules! check_in_tx {
    ($tx:expr, $pg:expr, $owner:expr, $limits:expr, $max_live:expr, $now:expr) => {{
        if $pg {
            sqlx::query("SELECT pg_advisory_xact_lock($1)")
                .bind($crate::create_limits::PG_LOCK_KEY)
                .execute(&mut *$tx)
                .await?;
        }
        sqlx::query("DELETE FROM project_creations WHERE created_ms < $1")
            .bind($now - $crate::create_limits::DAY_MS)
            .execute(&mut *$tx)
            .await?;
        let live: i64 = sqlx::query_scalar("SELECT count(*) FROM projects WHERE owner_id = $1")
            .bind($owner)
            .fetch_one(&mut *$tx)
            .await?;
        let first: Option<i64> =
            sqlx::query_scalar("SELECT first_ms FROM account_first_creates WHERE owner_id = $1")
                .bind($owner)
                .fetch_optional(&mut *$tx)
                .await?;
        let new = $crate::create_limits::is_new_account(first, $now);
        let mut refused: Option<$crate::create_limits::Refused> = None;
        if live >= $max_live {
            refused = Some($crate::create_limits::Refused::Live);
        }
        for (window, limit) in [
            (
                $crate::create_limits::HOUR_MS,
                $crate::create_limits::hourly_limit(&$limits, new),
            ),
            ($crate::create_limits::DAY_MS, $limits.per_account_day),
        ] {
            if refused.is_some() {
                break;
            }
            let freeing: Option<i64> = sqlx::query_scalar(
                "SELECT created_ms FROM project_creations \
                  WHERE owner_id = $1 AND created_ms > $2 \
                  ORDER BY created_ms DESC LIMIT 1 OFFSET $3",
            )
            .bind($owner)
            .bind($now - window)
            .bind(i64::from(limit) - 1)
            .fetch_optional(&mut *$tx)
            .await?;
            if let Some(at) = freeing {
                let mut wait = $crate::create_limits::retry_after(at, window, $now);
                if let (true, Some(first)) = (new, first) {
                    wait = wait.min($crate::create_limits::retry_after(
                        first,
                        $crate::create_limits::DAY_MS,
                        $now,
                    ));
                }
                refused = Some($crate::create_limits::Refused::Account {
                    retry_after_secs: wait,
                });
            }
        }
        if refused.is_none() {
            let freeing: Option<i64> = sqlx::query_scalar(
                "SELECT created_ms FROM project_creations WHERE created_ms > $1 \
                  ORDER BY created_ms DESC LIMIT 1 OFFSET $2",
            )
            .bind($now - $crate::create_limits::HOUR_MS)
            .bind(i64::from($limits.host_hour) - 1)
            .fetch_optional(&mut *$tx)
            .await?;
            if let Some(at) = freeing {
                refused = Some($crate::create_limits::Refused::Host {
                    retry_after_secs: $crate::create_limits::retry_after(
                        at,
                        $crate::create_limits::HOUR_MS,
                        $now,
                    ),
                });
            }
        }
        if refused.is_none() {
            sqlx::query("INSERT INTO project_creations (owner_id, created_ms) VALUES ($1, $2)")
                .bind($owner)
                .bind($now)
                .execute(&mut *$tx)
                .await?;
            sqlx::query(
                "INSERT INTO account_first_creates (owner_id, first_ms) VALUES ($1, $2) \
                 ON CONFLICT (owner_id) DO NOTHING",
            )
            .bind($owner)
            .bind($now)
            .execute(&mut *$tx)
            .await?;
        }
        refused
    }};
}
pub(crate) use check_in_tx;

/// The error a refusal answers with. A host-wide refusal is also an operator alarm: about fifty
/// accounts at their own limit can hold it, locking every other account out, so it is logged at
/// error and counted where the admin view shows it.
pub async fn refusal(db: &Db, refused: Refused, max_live: i64, owner: &str) -> ApiError {
    match refused {
        Refused::Live => ApiError::Conflict(format!("project limit reached ({max_live} per user)")),
        Refused::Account { retry_after_secs } => {
            tracing::warn!(
                owner,
                retry_after_secs,
                "project create refused: account creation limit"
            );
            ApiError::CreateLimited {
                host: false,
                retry_after_secs,
            }
        }
        Refused::Host { retry_after_secs } => {
            tracing::error!(
                owner,
                retry_after_secs,
                "project create refused: HOST creation limit reached; every account is locked out \
                 of creating projects until it frees"
            );
            if let Err(e) = record_host_refusal(db).await {
                tracing::error!(error = %e, "could not record the host creation-limit refusal");
            }
            ApiError::CreateLimited {
                host: true,
                retry_after_secs,
            }
        }
    }
}

async fn record_host_refusal(db: &Db) -> ApiResult<()> {
    let now = now_ms();
    crate::db_execute!(
        db,
        "INSERT INTO create_limit_alerts (scope, refusals, first_ms, last_ms) \
         VALUES ($1, 1, $2, $2) \
         ON CONFLICT (scope) DO UPDATE SET refusals = create_limit_alerts.refusals + 1, \
                                           last_ms = excluded.last_ms",
        HOST_SCOPE,
        now
    )?;
    Ok(())
}

/// What the operator's admin view shows.
#[derive(Debug, serde::Serialize)]
pub struct Usage {
    pub limits: Limits,
    pub host_creates_last_hour: i64,
    pub host_limit_refusals: Option<Refusals>,
}

#[derive(Debug, serde::Serialize)]
pub struct Limits {
    pub per_account_hour: u32,
    pub per_account_day: u32,
    pub host_hour: u32,
    pub new_account_hour: u32,
}

#[derive(Debug, serde::Serialize)]
pub struct Refusals {
    pub count: i64,
    pub first_at: String,
    pub last_at: String,
}

#[derive(sqlx::FromRow)]
struct AlertRow {
    refusals: i64,
    first_ms: i64,
    last_ms: i64,
}

fn rfc3339(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default()
}

pub async fn usage(db: &Db, limits: CreateLimits) -> ApiResult<Usage> {
    let recent: i64 = crate::db_scalar!(
        db,
        "SELECT count(*) FROM project_creations WHERE created_ms > $1",
        now_ms() - HOUR_MS
    )?;
    let alert: Option<AlertRow> = crate::db_fetch_optional!(
        db,
        "SELECT refusals, first_ms, last_ms FROM create_limit_alerts WHERE scope = $1",
        HOST_SCOPE
    )?;
    Ok(Usage {
        limits: Limits {
            per_account_hour: limits.per_account_hour,
            per_account_day: limits.per_account_day,
            host_hour: limits.host_hour,
            new_account_hour: limits.new_account_hour,
        },
        host_creates_last_hour: recent,
        host_limit_refusals: alert.map(|a| Refusals {
            count: a.refusals,
            first_at: rfc3339(a.first_ms),
            last_at: rfc3339(a.last_ms),
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::{hourly_limit, is_new_account, retry_after, DAY_MS};
    use crate::config::CreateLimits;

    #[test]
    fn an_account_is_new_for_exactly_its_first_day() {
        assert!(is_new_account(None, 0));
        assert!(is_new_account(Some(1_000), 1_000));
        assert!(is_new_account(Some(1_000), 1_000 + DAY_MS - 1));
        assert!(!is_new_account(Some(1_000), 1_000 + DAY_MS));
        assert!(!is_new_account(Some(1_000), 1_000 + 2 * DAY_MS));
    }

    #[test]
    fn a_new_account_gets_the_lower_of_the_two_hourly_limits() {
        let limits = CreateLimits::DEFAULT;
        assert_eq!(hourly_limit(&limits, true), 2);
        assert_eq!(hourly_limit(&limits, false), 10);
        let generous = CreateLimits {
            new_account_hour: 50,
            ..CreateLimits::DEFAULT
        };
        assert_eq!(hourly_limit(&generous, true), 10);
    }

    #[test]
    fn retry_after_rounds_up_and_is_never_zero() {
        assert_eq!(retry_after(0, 1000, 0), 1);
        assert_eq!(retry_after(0, 1500, 0), 2);
        assert_eq!(retry_after(0, 1000, 5000), 1);
        assert_eq!(retry_after(1000, 3_600_000, 1000), 3600);
    }
}
