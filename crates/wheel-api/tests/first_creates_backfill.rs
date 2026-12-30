// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Migration 0010 dates every account that already owns projects from its OLDEST one, so an
//! upgrade does not put existing accounts under the new-account creation limit. These tests stop a
//! database at schema 0009, seed projects, run the rest, and read what 0010 wrote.

use sqlx::migrate::Migrator;
use std::borrow::Cow;
use std::path::Path;

const BEFORE_BACKFILL: i64 = 9;

/// 2026-01-02T19:00:00Z, written with a +04:00 offset so it sorts AFTER the newer row as text.
const OLDEST: &str = "2026-01-02T23:00:00+04:00";
const OLDEST_MS: i64 = 1_767_380_400_000;
/// 2026-01-02T21:18:00Z.
const NEWER: &str = "2026-01-02T21:18:00Z";

async fn migrator(dir: &str) -> Migrator {
    Migrator::new(Path::new(env!("CARGO_MANIFEST_DIR")).join(dir))
        .await
        .expect("read migrations")
}

async fn up_to_0009(dir: &str) -> Migrator {
    let mut m = migrator(dir).await;
    let kept: Vec<_> = m
        .migrations
        .iter()
        .filter(|m| m.version <= BEFORE_BACKFILL)
        .cloned()
        .collect();
    assert!(
        kept.iter().any(|m| m.version == BEFORE_BACKFILL),
        "the stop point must exist"
    );
    m.migrations = Cow::Owned(kept);
    m
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_backfill_dates_an_account_from_its_oldest_project_and_an_unreadable_one_as_new() {
    let file = std::env::temp_dir().join(format!("wheel-backfill-{}.db", uuid::Uuid::new_v4()));
    let opts = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&file)
        .create_if_missing(true);
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .unwrap();

    up_to_0009("migrations_sqlite")
        .await
        .run(&pool)
        .await
        .unwrap();
    for (id, owner, at) in [
        ("p1", "dated", NEWER),
        ("p2", "dated", OLDEST),
        ("p3", "unreadable", "not a timestamp"),
    ] {
        sqlx::query("INSERT INTO projects (id, owner_id, name, created_at) VALUES (?, ?, ?, ?)")
            .bind(id)
            .bind(owner)
            .bind(id)
            .bind(at)
            .execute(&pool)
            .await
            .unwrap();
    }

    let before = now_ms();
    migrator("migrations_sqlite")
        .await
        .run(&pool)
        .await
        .unwrap();
    let after = now_ms();

    let first = |owner: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT first_ms FROM account_first_creates WHERE owner_id = ?",
            )
            .bind(owner)
            .fetch_optional(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(first("dated").await, Some(OLDEST_MS));
    let unreadable = first("unreadable")
        .await
        .expect("an unreadable account is still dated");
    assert!(
        (before - 1_000..=after + 1_000).contains(&unreadable),
        "an unreadable created_at dates the account as new: {unreadable} not in {before}..={after}"
    );
    pool.close().await;
    let _ = std::fs::remove_file(file);
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_backfill_dates_an_account_from_its_oldest_project() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        assert_ne!(
            std::env::var("WHEEL_CI_HAS_DB").as_deref(),
            Ok("1"),
            "WHEEL_CI_HAS_DB=1 but TEST_DATABASE_URL is unset"
        );
        eprintln!("skipping: TEST_DATABASE_URL not set");
        return;
    };
    // A schema of its own: the shared test database is already past 0010.
    let schema = format!("backfill_{}", uuid::Uuid::new_v4().simple());
    let admin = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await
        .unwrap();

    let path = format!("SET search_path TO {schema}, public");
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .after_connect(move |conn, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query(&path).execute(conn).await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .unwrap();

    let pool2 = pool.clone();
    let outcome = async move {
        let pool = pool2;
        up_to_0009("migrations").await.run(&pool).await.unwrap();
        for (owner, at) in [("dated", NEWER), ("dated", OLDEST), ("single", NEWER)] {
            sqlx::query(
                "INSERT INTO projects (id, owner_id, name, created_at) VALUES ($1, $2, 'p', $3::timestamptz)",
            )
            .bind(uuid::Uuid::new_v4())
            .bind(owner)
            .bind(at)
            .execute(&pool)
            .await
            .unwrap();
        }
        migrator("migrations").await.run(&pool).await.unwrap();
        sqlx::query_as::<_, (String, i64)>(
            "SELECT owner_id, first_ms FROM account_first_creates ORDER BY owner_id",
        )
        .fetch_all(&pool)
        .await
        .unwrap()
    };
    let rows = tokio::spawn(outcome).await;
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&admin)
        .await
        .unwrap();

    let rows = rows.expect("backfill run");
    assert_eq!(
        rows,
        vec![
            ("dated".to_string(), OLDEST_MS),
            ("single".to_string(), OLDEST_MS + 8_280_000),
        ]
    );
}
