// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The host's own durable state: which projects exist, their secrets, and whether they are
//! *supposed* to be running.
//!
//! This is what makes reconciliation-on-boot possible. The host is a single instance by design, so
//! if it restarts, the only record that project X should be running is here.

use super::{uid_floor, Chmod};
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};
use std::ops::Range;
use std::path::PathBuf;
use uuid::Uuid;

pub struct Store {
    conn: tokio::sync::Mutex<Connection>,
    /// Where project-owned files are found; see [`Store::floor_uids_from`].
    uid_dirs: Vec<PathBuf>,
    /// No allocation reaches this; see [`Store::floor_uids_from`].
    uid_end: u32,
}

/// Note: `desired_running` is not a field here. It is a query predicate — `all_desired_running`
/// filters on it in SQL — and carrying a stale copy around in memory would invite acting on it.
#[derive(Debug, Clone)]
pub struct ProjectRecord {
    pub id: Uuid,
    /// Base uid of this project's range. `None` until allocated (the docker backend never needs one).
    pub uid_base: Option<u32>,
    pub engine_secret: String,
    pub vault_key: String,
}

/// `host.db` and every file sqlite may keep beside it. All hold, or can hold, the secrets in it.
const DB_FILES: [&str; 4] = ["", "-wal", "-shm", "-journal"];

/// Leave nothing of the database open to group or other, and do it before sqlite opens it.
///
/// Tenants' processes share this machine, and these files hold every project's engine secret and
/// vault key. There is no window to race: sqlite gives each file it creates beside a database the
/// database's own mode, so a database that is 0600 before the first open stays that way, without a
/// process-wide umask that other threads would inherit.
#[cfg(unix)]
fn make_private(path: &str, chmod: Chmod) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("creating {path}"))?;
    for (file, mode) in exposed(path)? {
        tracing::warn!(
            file,
            mode = format!("{mode:o}"),
            "closing a database file left open"
        );
        chmod(std::path::Path::new(&file), 0o600)
            .map_err(|e| anyhow::anyhow!("refusing to start: cannot restrict {file}: {e}"))?;
    }
    close_copies(path, chmod)
}

/// Close stray copies too: a backup left beside the database must not keep every project down.
/// Only regular files, since a chmod through a symlink would land on whatever it points at.
#[cfg(unix)]
fn close_copies(path: &str, chmod: Chmod) -> Result<()> {
    for (file, mode) in exposed_copies(path)? {
        let kind =
            std::fs::symlink_metadata(&file).with_context(|| format!("inspecting {file}"))?;
        if !kind.is_file() {
            continue;
        }
        tracing::warn!(
            file,
            mode = format!("{mode:o}"),
            "closing a copy of the database left open"
        );
        chmod(std::path::Path::new(&file), 0o600)
            .map_err(|e| anyhow::anyhow!("refusing to start: cannot restrict {file}: {e}"))?;
    }
    Ok(())
}

/// The database files that group or other can still reach, with their modes.
#[cfg(unix)]
fn exposed(path: &str) -> Result<Vec<(String, u32)>> {
    use std::os::unix::fs::PermissionsExt;
    let mut found = Vec::new();
    for suffix in DB_FILES {
        let file = format!("{path}{suffix}");
        match std::fs::metadata(&file) {
            Ok(meta) if meta.is_file() && meta.permissions().mode() & 0o077 != 0 => {
                found.push((file, meta.permissions().mode() & 0o777));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("inspecting {file}")),
        }
    }
    Ok(found)
}

/// Refuse to run over a database a tenant can read: a filesystem may ignore a chmod.
#[cfg(unix)]
fn refuse_if_exposed(path: &str) -> Result<()> {
    let mut found = exposed(path)?;
    found.extend(exposed_copies(path)?);
    if let Some((file, mode)) = found.first() {
        anyhow::bail!("refusing to start: {file} is mode {mode:o}, readable beyond the host");
    }
    Ok(())
}

/// Anything else beside the database that is named after it, such as a backup, and open to group or
/// other.
#[cfg(unix)]
fn exposed_copies(path: &str) -> Result<Vec<(String, u32)>> {
    use std::os::unix::fs::PermissionsExt;
    let path = std::path::Path::new(path);
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Ok(Vec::new());
    };
    let name = name.to_string_lossy();
    let listing = || format!("listing {}", dir.display());
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(listing)? {
        let entry = entry.with_context(listing)?;
        let other = entry.file_name().to_string_lossy().into_owned();
        let Some(suffix) = other.strip_prefix(name.as_ref()) else {
            continue;
        };
        if DB_FILES.contains(&suffix) {
            continue;
        }
        let file = entry.path().display().to_string();
        let mode = entry
            .metadata()
            .with_context(|| format!("inspecting {file}"))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            found.push((file, mode & 0o777));
        }
    }
    Ok(found)
}

impl Store {
    pub fn open(path: &str) -> Result<Self> {
        Self::open_with(path, super::chmod)
    }

    fn open_with(path: &str, chmod: Chmod) -> Result<Self> {
        // Journalling is `wheel-sqlite`'s. This function used to have its own
        // copy, which is why the host kept crash-looping after the engine was
        // fixed: it handled a database that could not ENTER wal, and the
        // deployed one is already IN wal. This store opens before any engine
        // does, so it was the only thing in the logs.
        //
        // `true` = the host may take its database exclusively as a last
        // resort. It can afford to: one replica by contract, one connection
        // behind the mutex below. The engine passes `false` because
        // `tables::query` opens the file a second time.
        #[cfg(unix)]
        make_private(path, chmod)?;
        let conn = wheel_sqlite::open_configured(path, true)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS projects (
               id               TEXT PRIMARY KEY,
               engine_secret    TEXT NOT NULL,
               vault_key        TEXT NOT NULL,
               desired_running  INTEGER NOT NULL DEFAULT 0,
               -- Base uid of this project's range, for the process backend. UNIQUE because two
               -- projects sharing a uid would mean two tenants sharing a filesystem identity.
               uid_base         INTEGER UNIQUE,
               -- Set by root once the project's data dir is in the uid-split layout. Root's own
               -- record: a marker in the data dir is the engine's to delete (adversary B2).
               uid_split        INTEGER NOT NULL DEFAULT 0,
               -- The uid split migration's back-off (plan U4), JSON; root's own record, for the
               -- same reason as uid_split: the data dir is the engine's to change.
               migrate_backoff  TEXT,
               -- The pre-migration snapshot (E1), JSON; root's own, kept until the migration is
               -- through so a retry after a crash reuses it instead of retaking it.
               migrate_snapshot TEXT
             );
             -- The uid watermark lives outside the projects table on purpose. Deriving the next
             -- uid from max(uid_base) looked right and was not: deleting a project removes its
             -- uid_base, so the maximum falls back and the next project is handed a uid whose
             -- files may still be on disk. This row only ever climbs.
             CREATE TABLE IF NOT EXISTS uid_watermark (
               id       INTEGER PRIMARY KEY CHECK (id = 1),
               next_uid INTEGER NOT NULL
             );",
        )?;
        // Migrate databases created before uid allocation existed. sqlite has no
        // ADD COLUMN IF NOT EXISTS, so a duplicate-column error here is the success case.
        let _ = conn.execute("ALTER TABLE projects ADD COLUMN uid_base INTEGER", []);
        let _ = conn.execute(
            "ALTER TABLE projects ADD COLUMN uid_split INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute("ALTER TABLE projects ADD COLUMN migrate_backoff TEXT", []);
        let _ = conn.execute("ALTER TABLE projects ADD COLUMN migrate_snapshot TEXT", []);
        #[cfg(unix)]
        refuse_if_exposed(path)?;
        Ok(Store {
            conn: tokio::sync::Mutex::new(conn),
            uid_dirs: Vec::new(),
            uid_end: u32::MAX,
        })
    }

    /// Never hand out a uid at or below the owner of a top-level entry of `dirs`, now or at any
    /// later allocation, and never one at or past `uids.end`: owners outside `uids` are ignored.
    /// Returns the watermark.
    pub fn floor_uids_from(
        &mut self,
        dirs: Vec<PathBuf>,
        uids: Range<u32>,
        stride: u32,
    ) -> Result<u32> {
        anyhow::ensure!(stride > 0, "uid stride must be at least 1");
        self.uid_dirs = dirs;
        self.uid_end = uids.end;
        let tx = self.conn.get_mut().unchecked_transaction()?;
        let next = raise_watermark(&tx, &self.uid_dirs, &uids, stride)?;
        tx.commit()?;
        warn_if_nearly_exhausted(next, &uids, stride);
        Ok(next)
    }

    /// The base uid of every project that has one.
    pub(crate) async fn uid_bases(&self) -> Result<Vec<u32>> {
        let c = self.conn.lock().await;
        let mut stmt = c.prepare("SELECT uid_base FROM projects WHERE uid_base IS NOT NULL")?;
        let bases = stmt
            .query_map([], |r| r.get::<_, i64>(0))?
            .map(|base| base.map(|b| b as u32))
            .collect::<rusqlite::Result<_>>()?;
        Ok(bases)
    }

    /// Every uid below this may have been given out.
    pub(crate) async fn watermark(&self, range_start: u32) -> Result<u32> {
        let c = self.conn.lock().await;
        let next: Option<i64> = c
            .query_row("SELECT next_uid FROM uid_watermark WHERE id = 1", [], |r| {
                r.get(0)
            })
            .optional()?;
        Ok(next.map_or(range_start, |n| n as u32))
    }

    pub async fn upsert(&self, id: &Uuid, engine_secret: &str, vault_key: &str) -> Result<()> {
        let c = self.conn.lock().await;
        c.execute(
            "INSERT INTO projects (id, engine_secret, vault_key, desired_running)
             VALUES (?1, ?2, ?3, COALESCE((SELECT desired_running FROM projects WHERE id = ?1), 0))
             ON CONFLICT(id) DO UPDATE SET engine_secret = ?2, vault_key = ?3",
            rusqlite::params![id.to_string(), engine_secret, vault_key],
        )?;
        Ok(())
    }

    pub async fn get(&self, id: &Uuid) -> Result<Option<ProjectRecord>> {
        let c = self.conn.lock().await;
        let mut stmt =
            c.prepare("SELECT engine_secret, vault_key, uid_base FROM projects WHERE id = ?1")?;
        let mut rows = stmt.query(rusqlite::params![id.to_string()])?;
        match rows.next()? {
            None => Ok(None),
            Some(r) => Ok(Some(ProjectRecord {
                id: *id,
                uid_base: r.get::<_, Option<i64>>(2)?.map(|v| v as u32),
                engine_secret: r.get(0)?,
                vault_key: r.get(1)?,
            })),
        }
    }

    /// Allocate this project's uid range, or return the one it already has.
    ///
    /// Two properties matter, and both are about not letting one tenant inherit another's identity:
    ///
    /// * **Never recycled, even after the project is deleted.** A uid is a filesystem identity,
    ///   so handing a freed one to a new project would give that tenant ownership of anything the
    ///   old one left on disk. The next uid therefore comes from a watermark that only climbs, not
    ///   from `max(uid_base)` — deleting a row removes its uid_base, and the maximum would fall
    ///   back and re-issue it. That version passed on a laptop only because the test needed root
    ///   and was being skipped.
    /// * **Allocated under one transaction.** Reading the watermark and writing it back separately
    ///   is a race: two concurrent provisions would take the same base and one would silently win,
    ///   leaving two projects sharing a uid. The UNIQUE constraint is the backstop, the
    ///   transaction is what stops it happening.
    ///
    /// Each project owns `stride` consecutive uids: the engine runs at `base`, and per-node
    /// children get `base + 1 ..= base + stride - 1` (ADVERSARY F007 — the isolation boundary is
    /// the node, not the project).
    pub async fn allocate_uid(&self, id: &Uuid, range_start: u32, stride: u32) -> Result<u32> {
        self.allocate_uid_after(id, range_start, stride, |_| Ok(()))
            .await
    }

    /// As [`Store::allocate_uid`], running `prepare` on a new base before it is recorded. If
    /// `prepare` fails nothing is allocated, so it runs again on the next attempt.
    pub(crate) async fn allocate_uid_after(
        &self,
        id: &Uuid,
        range_start: u32,
        stride: u32,
        prepare: impl FnOnce(u32) -> Result<()>,
    ) -> Result<u32> {
        anyhow::ensure!(stride > 0, "uid stride must be at least 1");
        let c = self.conn.lock().await;
        let tx = c.unchecked_transaction()?;

        let existing: Option<i64> = tx
            .query_row(
                "SELECT uid_base FROM projects WHERE id = ?1",
                rusqlite::params![id.to_string()],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        if let Some(base) = existing {
            return Ok(base as u32);
        }

        let uids = range_start..self.uid_end;
        let mut base = raise_watermark(&tx, &self.uid_dirs, &uids, stride)?;
        while uid_floor::holds_reserved(base, stride) {
            base = base.checked_add(stride).context("uid range exhausted")?;
        }
        let next = base
            .checked_add(stride)
            .filter(|&next| next <= uids.end)
            .context("uid range exhausted")?;
        tx.execute(
            "UPDATE uid_watermark SET next_uid = ?1 WHERE id = 1",
            rusqlite::params![next as i64],
        )?;

        let updated = tx.execute(
            "UPDATE projects SET uid_base = ?2 WHERE id = ?1",
            rusqlite::params![id.to_string(), base as i64],
        )?;
        anyhow::ensure!(updated == 1, "cannot allocate a uid for an unknown project");
        prepare(base)?;
        tx.commit()?;
        warn_if_nearly_exhausted(next, &uids, stride);
        Ok(base)
    }

    pub async fn set_desired_running(&self, id: &Uuid, running: bool) -> Result<()> {
        let c = self.conn.lock().await;
        c.execute(
            "UPDATE projects SET desired_running = ?2 WHERE id = ?1",
            rusqlite::params![id.to_string(), running as i64],
        )?;
        Ok(())
    }

    /// Whether the host means this project to run (`None`: no such project).
    pub async fn desired_running(&self, id: &Uuid) -> Result<Option<bool>> {
        let c = self.conn.lock().await;
        Ok(c.query_row(
            "SELECT desired_running FROM projects WHERE id = ?1",
            rusqlite::params![id.to_string()],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
        .map(|v| v != 0))
    }

    /// Whether root has recorded this project's data dir as migrated to the uid split.
    pub async fn uid_split(&self, id: &Uuid) -> Result<bool> {
        let c = self.conn.lock().await;
        let split: Option<i64> = c
            .query_row(
                "SELECT uid_split FROM projects WHERE id = ?1",
                rusqlite::params![id.to_string()],
                |r| r.get(0),
            )
            .optional()?;
        Ok(split == Some(1))
    }

    /// Records the project's data dir as migrated. Never cleared: a split dir never goes back.
    pub async fn mark_uid_split(&self, id: &Uuid) -> Result<()> {
        let c = self.conn.lock().await;
        c.execute(
            "UPDATE projects SET uid_split = 1 WHERE id = ?1",
            rusqlite::params![id.to_string()],
        )?;
        Ok(())
    }

    /// The project's uid split back-off record as root stored it (JSON), if any.
    pub async fn migrate_backoff(&self, id: &Uuid) -> Result<Option<String>> {
        let c = self.conn.lock().await;
        Ok(c.query_row(
            "SELECT migrate_backoff FROM projects WHERE id = ?1",
            rusqlite::params![id.to_string()],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten())
    }

    /// Stores (`Some`) or clears (`None`) the back-off record.
    pub async fn set_migrate_backoff(&self, id: &Uuid, record: Option<&str>) -> Result<()> {
        let c = self.conn.lock().await;
        c.execute(
            "UPDATE projects SET migrate_backoff = ?2 WHERE id = ?1",
            rusqlite::params![id.to_string(), record],
        )?;
        Ok(())
    }

    /// The project's pre-migration snapshot as root stored it (JSON), if any.
    pub async fn migrate_snapshot(&self, id: &Uuid) -> Result<Option<String>> {
        let c = self.conn.lock().await;
        Ok(c.query_row(
            "SELECT migrate_snapshot FROM projects WHERE id = ?1",
            rusqlite::params![id.to_string()],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten())
    }

    /// Stores (`Some`) or clears (`None`) the snapshot. A stored one is checkpointed into the
    /// database file before this returns: the engine's migration step runs next, and a crash after
    /// it must find the snapshot (synchronous=NORMAL alone does not sync a WAL commit).
    pub async fn set_migrate_snapshot(&self, id: &Uuid, snapshot: Option<&str>) -> Result<()> {
        let c = self.conn.lock().await;
        let n = c.execute(
            "UPDATE projects SET migrate_snapshot = ?2 WHERE id = ?1",
            rusqlite::params![id.to_string(), snapshot],
        )?;
        anyhow::ensure!(n == 1, "no project {id} to keep a migration snapshot for");
        if snapshot.is_some() {
            let busy: i64 = c.query_row("PRAGMA wal_checkpoint(FULL)", [], |r| r.get(0))?;
            anyhow::ensure!(
                busy == 0,
                "host.db: the checkpoint that makes the snapshot durable was blocked"
            );
        }
        Ok(())
    }

    pub async fn delete(&self, id: &Uuid) -> Result<()> {
        let c = self.conn.lock().await;
        c.execute(
            "DELETE FROM projects WHERE id = ?1",
            rusqlite::params![id.to_string()],
        )?;
        Ok(())
    }

    /// Every project the host has a record of.
    pub async fn all_ids(&self) -> Result<Vec<Uuid>> {
        let c = self.conn.lock().await;
        let mut stmt = c.prepare("SELECT id FROM projects")?;
        let ids = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .filter_map(|r| r.ok().and_then(|s| Uuid::parse_str(&s).ok()))
            .collect();
        Ok(ids)
    }

    /// Projects that were running when we last knew — the set to restore on boot.
    pub async fn all_desired_running(&self) -> Result<Vec<ProjectRecord>> {
        let c = self.conn.lock().await;
        let mut stmt = c.prepare(
            "SELECT id, engine_secret, vault_key FROM projects WHERE desired_running = 1",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        let mut skipped = 0usize;
        for row in rows {
            // One unreadable row must not cost every other tenant their restore. This used to be
            // `row?`, which aborted the whole list -- and the caller treats an error here by
            // skipping reconcile entirely, so a single malformed row left EVERY project stopped
            // after a host restart, with nothing naming the row. Same shape as the engine's
            // board::list, and the same fix: skip the row, keep the set, say which one and why.
            let (id, engine_secret, vault_key) = match row {
                Ok(t) => t,
                Err(e) => {
                    skipped += 1;
                    tracing::error!(
                        error = %e,
                        "unreadable row in projects; that project will NOT be restored"
                    );
                    continue;
                }
            };
            match Uuid::parse_str(&id) {
                Ok(id) => out.push(ProjectRecord {
                    id,
                    uid_base: None,
                    engine_secret,
                    vault_key,
                }),
                Err(e) => {
                    skipped += 1;
                    // The id is safe to log; the other two columns are the crown jewels.
                    tracing::error!(
                        id = %id,
                        error = %e,
                        "project row has an unparseable id; that project will NOT be restored"
                    );
                }
            }
        }
        if skipped > 0 {
            tracing::error!(
                skipped,
                restored = out.len(),
                "some projects were skipped and will stay stopped until their rows are repaired"
            );
        }
        Ok(out)
    }
}

/// The blocks used and in total, once at least 80% are used.
fn nearly_exhausted(watermark: u32, uids: &Range<u32>, stride: u32) -> Option<(u32, u32)> {
    let total = uids.end.saturating_sub(uids.start) / stride;
    let used = (watermark.saturating_sub(uids.start) / stride).min(total);
    (u64::from(used) * 5 >= u64::from(total) * 4).then_some((used, total))
}

fn warn_if_nearly_exhausted(watermark: u32, uids: &Range<u32>, stride: u32) {
    if let Some((used, total)) = nearly_exhausted(watermark, uids, stride) {
        tracing::warn!(
            used,
            total,
            "uid blocks are running out and are never reused; raise UID_RANGE_END"
        );
    }
}

/// Seed the watermark on first use, lift it over what is on disk, and read it. Deliberately NOT
/// `max(uid_base)`: deleting a project removes its uid_base, so the maximum falls back and the
/// next project is handed a uid whose files may still be there. This row only ever climbs.
fn raise_watermark(
    c: &Connection,
    dirs: &[PathBuf],
    uids: &Range<u32>,
    stride: u32,
) -> Result<u32> {
    let range_start = uids.start;
    let floor = uid_floor::floor(dirs, uids, stride)?.unwrap_or(range_start);
    c.execute(
        "INSERT OR IGNORE INTO uid_watermark (id, next_uid) VALUES (1, ?1)",
        rusqlite::params![range_start as i64],
    )?;
    let raised = c.execute(
        "UPDATE uid_watermark SET next_uid = ?1 WHERE id = 1 AND next_uid < ?1",
        rusqlite::params![floor as i64],
    )?;
    if raised > 0 {
        tracing::error!(
            watermark = floor,
            "FILES ON DISK BELONG TO UIDS host.db NEVER HANDED OUT: it was lost, reset or \
             replaced, or something that is not a tenant owns a file in a shared temp directory \
             as one of them. The watermark is raised past them; find out which"
        );
    }
    Ok(
        c.query_row("SELECT next_uid FROM uid_watermark WHERE id = 1", [], |r| {
            r.get::<_, i64>(0)
        })? as u32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn store() -> (Store, String) {
        let path = std::env::temp_dir()
            .join(format!("wheel-store-{}.db", Uuid::new_v4().simple()))
            .display()
            .to_string();
        (Store::open(&path).unwrap(), path)
    }

    async fn project(s: &Store) -> Uuid {
        let id = Uuid::new_v4();
        s.upsert(&id, "engine-secret", "vault-key").await.unwrap();
        id
    }

    /// One bad row must not cost every other tenant their restore.
    ///
    /// The engine hit this exact shape on 2026-09-07: `board::list` parsed every row's id and
    /// failed whole on the first bad one, so one unreadable row took the board down — and the board
    /// was the thing that would have told you which row was bad. This function had the same
    /// structure, and its caller is worse: `reconcile_on_boot` treats an error here by skipping
    /// reconcile ENTIRELY, so a single malformed id left every project on the host stopped after a
    /// restart, with nothing naming the cause.
    ///
    /// A partial restore, a hand-edited row, or an older schema all produce this.
    #[tokio::test]
    async fn allocation_skips_the_block_that_holds_nobody() {
        let (mut s, _) = store();
        s.floor_uids_from(Vec::new(), 65_408..70_000, 64).unwrap();
        for expected in [65_408, 65_536, 65_600] {
            let id = project(&s).await;
            assert_eq!(s.allocate_uid(&id, 65_408, 64).await.unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn allocation_never_hands_out_the_probe_block() {
        let probe = crate::host::config::PROBE_BLOCK_BASE;
        let (mut s, _) = store();
        s.floor_uids_from(Vec::new(), probe - 64..probe + 192, 64)
            .unwrap();
        let mut bases = Vec::new();
        for _ in 0..3 {
            let id = project(&s).await;
            bases.push(s.allocate_uid(&id, probe - 64, 64).await.unwrap());
        }
        assert_eq!(bases, [probe - 64, probe + 64, probe + 128]);
        let id = project(&s).await;
        assert!(s.allocate_uid(&id, probe - 64, 64).await.is_err());
    }

    #[test]
    fn the_range_is_nearly_exhausted_from_four_fifths() {
        let uids = 20_000..20_640;
        assert_eq!(nearly_exhausted(20_448, &uids, 64), None);
        assert_eq!(nearly_exhausted(20_512, &uids, 64), Some((8, 10)));
        assert_eq!(nearly_exhausted(30_000, &uids, 64), Some((10, 10)));
    }

    #[tokio::test]
    async fn allocation_stops_at_the_end_of_the_range() {
        let (mut s, _) = store();
        s.floor_uids_from(Vec::new(), 20_000..20_128, 64).unwrap();
        for base in [20_000, 20_064] {
            let id = project(&s).await;
            assert_eq!(s.allocate_uid(&id, 20_000, 64).await.unwrap(), base);
        }
        let id = project(&s).await;
        let refusal = s.allocate_uid(&id, 20_000, 64).await.unwrap_err();
        assert!(refusal.to_string().contains("exhausted"), "{refusal}");
    }

    #[tokio::test]
    async fn one_unreadable_row_does_not_cost_the_others_their_restore() {
        let (s, path) = store();
        let good = project(&s).await;
        s.set_desired_running(&good, true).await.unwrap();

        // The row has to be genuinely UNREADABLE, not merely wrong, or it exercises the uuid
        // branch (already safe) instead of the per-row read error (the dangerous one).
        //
        // It took two tries to get a fixture that is actually unreadable. "not-a-uuid" reads back
        // fine and only fails to PARSE. An integer does not work either: the column is declared
        // TEXT, so sqlite's type affinity quietly converts 12345 to '12345' on the way in and it
        // reads back as a String. A BLOB of invalid UTF-8 is the one thing affinity leaves alone,
        // so `get::<String>` genuinely fails on it.
        let side = rusqlite::Connection::open(&path).unwrap();
        side.execute(
            "INSERT INTO projects (id, engine_secret, vault_key, desired_running) \
             VALUES (?1, ?2, ?3, 1)",
            rusqlite::params![
                Uuid::new_v4().to_string(),
                vec![0xffu8, 0xfe, 0xfd],
                "vault-key"
            ],
        )
        .unwrap();
        drop(side);

        let restored = s
            .all_desired_running()
            .await
            .expect("a malformed row must not fail the whole read");

        let ids: Vec<Uuid> = restored.iter().map(|r| r.id).collect();
        assert_eq!(
            ids,
            vec![good],
            "the good project was lost because a neighbouring row was bad"
        );
    }

    /// Skipping the bad row must not hide the good ones behind it — order is not a defence.
    #[tokio::test]
    async fn a_bad_row_does_not_hide_well_formed_rows_after_it() {
        let (s, path) = store();
        let side = rusqlite::Connection::open(&path).unwrap();
        side.execute(
            "INSERT INTO projects (id, engine_secret, vault_key, desired_running) \
             VALUES (?1, ?2, ?3, 1)",
            rusqlite::params![
                Uuid::new_v4().to_string(),
                vec![0xffu8, 0xfe, 0xfd],
                "vault-key"
            ],
        )
        .unwrap();
        drop(side);

        let a = project(&s).await;
        let b = project(&s).await;
        s.set_desired_running(&a, true).await.unwrap();
        s.set_desired_running(&b, true).await.unwrap();

        let restored = s
            .all_desired_running()
            .await
            .expect("read past the bad row");
        let mut ids: Vec<Uuid> = restored.iter().map(|r| r.id).collect();
        ids.sort();
        let mut want = vec![a, b];
        want.sort();
        assert_eq!(ids, want, "rows after the malformed one were dropped");
    }

    #[tokio::test]
    async fn an_unknown_project_reads_back_as_none() {
        let (s, _p) = store();
        assert!(s.get(&Uuid::new_v4()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_uid_is_sticky_for_the_life_of_a_project() {
        let (s, _p) = store();
        let id = project(&s).await;
        let first = s.allocate_uid(&id, 20_000, 64).await.unwrap();
        assert_eq!(s.allocate_uid(&id, 20_000, 64).await.unwrap(), first);
        assert_eq!(s.get(&id).await.unwrap().unwrap().uid_base, Some(first));
    }

    #[tokio::test]
    async fn two_projects_never_share_a_uid() {
        let (s, _p) = store();
        let (a, b) = (project(&s).await, project(&s).await);
        let ua = s.allocate_uid(&a, 20_000, 64).await.unwrap();
        let ub = s.allocate_uid(&b, 20_000, 64).await.unwrap();
        assert_ne!(ua, ub);
        assert_eq!(ub - ua, 64, "each project owns a whole stride");
    }

    /// The invariant the watermark exists for. A uid is a filesystem identity: reissuing a deleted
    /// project's uid hands the next tenant ownership of whatever the old one left on disk. Deriving
    /// the next uid from `max(uid_base)` looks equivalent and is not, because deleting the row
    /// removes the maximum.
    #[tokio::test]
    async fn a_deleted_projects_uid_is_never_reissued() {
        let (s, _p) = store();
        let first = project(&s).await;
        let taken = s.allocate_uid(&first, 20_000, 64).await.unwrap();
        s.delete(&first).await.unwrap();

        let second = project(&s).await;
        let fresh = s.allocate_uid(&second, 20_000, 64).await.unwrap();
        assert!(
            fresh > taken,
            "uid {fresh} was reissued after {taken} was freed"
        );
    }

    /// The same invariant across a host restart, which is when it actually matters: the watermark
    /// has to be durable, not merely correct in one process.
    #[tokio::test]
    async fn the_watermark_survives_reopening_the_database() {
        let (s, path) = store();
        let first = project(&s).await;
        let taken = s.allocate_uid(&first, 20_000, 64).await.unwrap();
        s.delete(&first).await.unwrap();
        drop(s);

        let s = Store::open(&path).unwrap();
        let second = project(&s).await;
        assert!(s.allocate_uid(&second, 20_000, 64).await.unwrap() > taken);
    }

    /// A uid that owns something we made. Root can name one; anyone else only has their own.
    #[cfg(unix)]
    fn owned_dir(parent: &std::path::Path, name: &str) -> u32 {
        use std::os::unix::fs::MetadataExt;
        let dir = parent.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        // SAFETY: geteuid takes no arguments and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            std::os::unix::fs::chown(&dir, Some(30_000), None).unwrap();
        }
        std::fs::metadata(&dir).unwrap().uid()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_lost_database_does_not_reissue_a_uid_that_still_owns_a_project() {
        let dir = std::env::temp_dir().join(format!("wheel-floor-{}", Uuid::new_v4()));
        let projects = dir.join("projects");
        let owner = owned_dir(&projects, "old");
        let start = owner.saturating_sub(1_000).max(1);
        let db = dir.join("host.db").display().to_string();
        {
            let s = Store::open(&db).unwrap();
            let id = project(&s).await;
            assert!(s.allocate_uid(&id, start, 64).await.unwrap() <= owner);
        }
        for suffix in DB_FILES {
            std::fs::remove_file(format!("{db}{suffix}")).ok();
        }

        let mut s = Store::open(&db).unwrap();
        let next = s
            .floor_uids_from(vec![projects], start..u32::MAX, 64)
            .unwrap();
        let id = project(&s).await;
        let base = s.allocate_uid(&id, start, 64).await.unwrap();

        assert!(base > owner, "base {base} reissues {owner}");
        assert_eq!(base, next);
        assert_eq!((base - start) % 64, 0);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The floor is read again at each allocation, not only when the host starts.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_allocation_sees_files_that_appeared_after_boot() {
        let dir = std::env::temp_dir().join(format!("wheel-floor-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Store::open(&dir.join("host.db").display().to_string()).unwrap();
        let watched = dir.join("run");
        // SAFETY: geteuid takes no arguments and cannot fail.
        let owner = match unsafe { libc::geteuid() } {
            0 => 30_000,
            uid => uid,
        };
        let start = owner.saturating_sub(1_000).max(1);
        assert_eq!(
            s.floor_uids_from(vec![watched.clone()], start..u32::MAX, 64)
                .unwrap(),
            start
        );

        owned_dir(&watched, "late");
        let id = project(&s).await;

        assert!(s.allocate_uid(&id, start, 64).await.unwrap() > owner);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn a_base_that_could_not_be_prepared_is_not_allocated() {
        let (s, _p) = store();
        let id = project(&s).await;

        let failed = s
            .allocate_uid_after(&id, 20_000, 64, |_| anyhow::bail!("still in the way"))
            .await;

        assert!(failed.is_err());
        assert_eq!(s.get(&id).await.unwrap().unwrap().uid_base, None);
        assert_eq!(s.watermark(20_000).await.unwrap(), 20_000);
    }

    #[tokio::test]
    async fn a_uid_cannot_be_allocated_for_a_project_that_does_not_exist() {
        let (s, _p) = store();
        assert!(s.allocate_uid(&Uuid::new_v4(), 20_000, 64).await.is_err());
    }

    #[tokio::test]
    async fn a_stride_of_zero_is_refused_rather_than_overlapping_every_project() {
        let (s, _p) = store();
        let id = project(&s).await;
        assert!(s.allocate_uid(&id, 20_000, 0).await.is_err());
    }

    #[tokio::test]
    async fn an_exhausted_uid_range_is_an_error_not_a_wrapped_uid() {
        let (s, _p) = store();
        let id = project(&s).await;
        assert!(s.allocate_uid(&id, u32::MAX - 8, 64).await.is_err());
    }

    #[tokio::test]
    async fn re_provisioning_rotates_the_secrets_and_keeps_everything_else() {
        let (s, _p) = store();
        let id = project(&s).await;
        let uid = s.allocate_uid(&id, 20_000, 64).await.unwrap();
        s.set_desired_running(&id, true).await.unwrap();

        s.upsert(&id, "rotated-secret", "rotated-key")
            .await
            .unwrap();

        let rec = s.get(&id).await.unwrap().unwrap();
        assert_eq!(rec.engine_secret, "rotated-secret");
        assert_eq!(rec.vault_key, "rotated-key");
        assert_eq!(
            rec.uid_base,
            Some(uid),
            "re-provisioning must not move a uid"
        );
        assert_eq!(
            s.all_desired_running().await.unwrap().len(),
            1,
            "re-provisioning must not stop a running project"
        );
    }

    #[tokio::test]
    async fn only_projects_meant_to_be_running_are_restored_on_boot() {
        let (s, _p) = store();
        let (running, stopped) = (project(&s).await, project(&s).await);
        s.set_desired_running(&running, true).await.unwrap();

        let restored = s.all_desired_running().await.unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].id, running);
        assert_eq!(restored[0].engine_secret, "engine-secret");
        assert!(restored.iter().all(|r| r.id != stopped));
    }

    #[tokio::test]
    async fn stopping_and_deleting_both_drop_a_project_from_the_restore_set() {
        let (s, _p) = store();
        let (a, b) = (project(&s).await, project(&s).await);
        s.set_desired_running(&a, true).await.unwrap();
        s.set_desired_running(&b, true).await.unwrap();

        s.set_desired_running(&a, false).await.unwrap();
        s.delete(&b).await.unwrap();

        assert!(s.all_desired_running().await.unwrap().is_empty());
        assert!(s.get(&b).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn deleting_a_project_that_was_never_there_is_not_an_error() {
        let (s, _p) = store();
        assert!(s.delete(&Uuid::new_v4()).await.is_ok());
    }

    /// Two provisions arriving together must not take the same base. The UNIQUE constraint is the
    /// backstop; this asserts the transaction stops it happening in the first place.
    #[tokio::test]
    async fn concurrent_allocations_take_distinct_ranges() {
        let (s, _p) = store();
        let s = Arc::new(s);
        let mut ids = Vec::new();
        for _ in 0..8 {
            ids.push(project(&s).await);
        }

        let mut handles = Vec::new();
        for id in ids {
            let s = Arc::clone(&s);
            handles.push(tokio::spawn(async move {
                s.allocate_uid(&id, 20_000, 64).await
            }));
        }
        let mut bases = Vec::new();
        for h in handles {
            bases.push(h.await.unwrap().unwrap());
        }
        bases.sort_unstable();
        let unique = bases.len();
        bases.dedup();
        assert_eq!(bases.len(), unique, "two projects were handed the same uid");
    }
}

#[cfg(test)]
mod journal_mode_tests {
    use super::*;

    /// The production failure itself, reproduced: a filesystem that cannot give sqlite a `-shm`.
    ///
    /// A directory standing where the file belongs is QA's trick from the engine's gate, and it is
    /// the same symptom -- WAL reports success and the first write fails. Without exclusive locking
    /// this is the crash loop; with it sqlite never looks at the path.
    #[tokio::test]
    async fn a_volume_that_cannot_give_us_a_shm_file_still_boots() {
        let dir = std::env::temp_dir().join(format!("wheel-host-noshm-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("host.db");
        std::fs::create_dir(dir.join("host.db-shm")).unwrap();

        let store = Store::open(&path.display().to_string()).expect("the host must still open");
        let id = Uuid::new_v4();
        store.upsert(&id, "s", "dg").await.expect("and still write");
        store.set_desired_running(&id, true).await.unwrap();
        assert_eq!(store.all_desired_running().await.unwrap().len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Exclusive locking is the escape hatch, not the default, and this is what it costs.
    ///
    /// On a filesystem that can host a `-shm` the host stays on an ordinary connection, so an
    /// operator can still open `host.db` with sqlite3 and a test can still break it from outside.
    /// Taking the lock everywhere would have removed both, and two host tests caught exactly that.
    #[tokio::test]
    async fn the_split_record_is_roots_and_survives_a_secret_rotation() {
        let dir = std::env::temp_dir().join(format!("wheel-host-split-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("host.db").display().to_string()).unwrap();
        let id = Uuid::new_v4();
        assert!(!store.uid_split(&id).await.unwrap(), "no record");
        store.upsert(&id, "s", "dg").await.unwrap();
        assert!(!store.uid_split(&id).await.unwrap());
        store.mark_uid_split(&id).await.unwrap();
        store.upsert(&id, "s2", "dg2").await.unwrap();
        assert!(store.uid_split(&id).await.unwrap());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn the_migration_backoff_is_roots_and_survives_a_secret_rotation() {
        let dir = std::env::temp_dir().join(format!("wheel-host-backoff-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("host.db").display().to_string()).unwrap();
        let id = Uuid::new_v4();
        assert_eq!(
            store.migrate_backoff(&id).await.unwrap(),
            None,
            "no project"
        );
        store.upsert(&id, "s", "dg").await.unwrap();
        assert_eq!(store.migrate_backoff(&id).await.unwrap(), None);
        store.set_migrate_backoff(&id, Some("{}")).await.unwrap();
        store.upsert(&id, "s2", "dg2").await.unwrap();
        assert_eq!(
            store.migrate_backoff(&id).await.unwrap().as_deref(),
            Some("{}")
        );
        store.set_migrate_backoff(&id, None).await.unwrap();
        assert_eq!(store.migrate_backoff(&id).await.unwrap(), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn the_migration_snapshot_is_roots_survives_an_upsert_and_needs_a_project() {
        let dir = std::env::temp_dir().join(format!("wheel-host-snap-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("host.db").display().to_string();
        let store = Store::open(&path).unwrap();
        let id = Uuid::new_v4();
        assert!(
            store.set_migrate_snapshot(&id, Some("{}")).await.is_err(),
            "never silently dropped"
        );
        store.upsert(&id, "s", "dg").await.unwrap();
        assert_eq!(store.migrate_snapshot(&id).await.unwrap(), None);
        store.set_migrate_snapshot(&id, Some("{}")).await.unwrap();
        store.upsert(&id, "s2", "dg2").await.unwrap();
        drop(store);
        let reopened = Store::open(&path).unwrap();
        assert_eq!(
            reopened.migrate_snapshot(&id).await.unwrap().as_deref(),
            Some("{}")
        );
        reopened.set_migrate_snapshot(&id, None).await.unwrap();
        assert_eq!(reopened.migrate_snapshot(&id).await.unwrap(), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn a_normal_volume_is_left_open_to_other_readers() {
        let dir = std::env::temp_dir().join(format!("wheel-host-open-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("host.db");

        let store = Store::open(&path.display().to_string()).unwrap();
        store.upsert(&Uuid::new_v4(), "s", "dg").await.unwrap();

        let second = Connection::open(&path).unwrap();
        let n: i64 = second
            .query_row("SELECT count(*) FROM projects", [], |r| r.get(0))
            .expect("a second connection must still be able to read host.db");
        assert_eq!(n, 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The host reconciles from this database on every boot, so a journal mode it cannot open is a
    /// crash loop, and one it cannot write to is a host that comes up having forgotten every
    /// project.
    #[tokio::test]
    async fn the_store_takes_writes_whichever_journal_mode_it_settled_on() {
        let dir = std::env::temp_dir().join(format!("wheel-host-store-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("host.db").display().to_string();

        let store = Store::open(&path).unwrap();
        let id = Uuid::new_v4();
        store.upsert(&id, "engine-secret", "dmF1bHQ").await.unwrap();
        store.set_desired_running(&id, true).await.unwrap();
        assert!(store.get(&id).await.unwrap().is_some());

        // Reopening is what a restart does, and restoring what was running is the whole job.
        drop(store);
        let again = Store::open(&path).unwrap();
        assert_eq!(again.all_desired_running().await.unwrap().len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The deployed shape, and the one that has actually been failing: the host database is
    /// ALREADY in WAL and has to be converted away from it.
    ///
    /// `journal_mode` persists in the file header, so every boot rediscovers WAL; and LEAVING wal
    /// needs a checkpoint, which on the deployed volume needs the `-shm` that cannot be resized.
    /// The host's store had its own copy of this logic which handled only "wal cannot be ENTERED",
    /// so it crash-looped after the engine was fixed -- and the store opens before any engine
    /// does, so it was the only thing in the logs.
    #[tokio::test]
    async fn a_host_database_already_in_wal_is_converted_and_still_serves_a_second_connection() {
        let dir = std::env::temp_dir().join(format!("wheel-host-wal-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("host.db");

        {
            let seed = Connection::open(&path).unwrap();
            seed.pragma_update(None, "journal_mode", "WAL").unwrap();
            seed.execute_batch("CREATE TABLE keep (a TEXT); INSERT INTO keep VALUES ('x');")
                .unwrap();
            let mode: String = seed
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .unwrap();
            assert_eq!(mode, "wal", "premise of this test");
        }

        // SAFETY: single-threaded test; restored before returning.
        unsafe { std::env::set_var("WHEEL_SQLITE_JOURNAL", "TRUNCATE") };
        let store = Store::open(&path.display().to_string()).unwrap();
        unsafe { std::env::remove_var("WHEEL_SQLITE_JOURNAL") };

        // It boots, and it works.
        let id = Uuid::new_v4();
        store.upsert(&id, "s", "dg").await.unwrap();
        store.set_desired_running(&id, true).await.unwrap();
        assert_eq!(store.all_desired_running().await.unwrap().len(), 1);

        let second = Connection::open(&path).unwrap();
        let mode: String = second
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        // Only WAL is recorded in the file header; the rollback modes are a
        // property of the connection, so a fresh one reports its own default
        // (`delete`) whatever the store chose. What matters -- and the whole
        // reason the host crash-looped -- is that the file is no longer WAL,
        // because that flag is the part that persists and is rediscovered on
        // every boot. Asserting `truncate` here tests sqlite's defaults, not
        // the conversion; I wrote that first and this test failed correctly.
        assert_ne!(
            mode, "wal",
            "the host database is still in wal: the conversion did not stick"
        );
        // Rows written before the conversion survived it.
        let n: i64 = second
            .query_row("SELECT count(*) FROM keep", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "the WAL contents were lost in the conversion");
        // And the transient exclusive lock was given back: a second connection can WRITE.
        second
            .execute("INSERT INTO keep VALUES ('y')", [])
            .expect("the host kept the exclusive lock -- nothing else can open its database");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A volume that cannot host a `-shm` index must not stop the host from opening its database.
    /// The proof is a real transaction rather than the pragma's return value, because the shared
    /// memory is mapped on the first write lock -- which is why the pragma reported success in
    /// production while every boot then died on "disk I/O error ... xShmMap".
    #[tokio::test]
    async fn a_rollback_journal_is_a_working_fallback() {
        let dir = std::env::temp_dir().join(format!("wheel-host-tr-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("host.db");

        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "journal_mode", "TRUNCATE")
            .unwrap();
        drop(conn);

        let store = Store::open(&path.display().to_string()).unwrap();
        let id = Uuid::new_v4();
        store.upsert(&id, "s", "dg").await.unwrap();
        store.set_desired_running(&id, true).await.unwrap();
        assert_eq!(store.all_desired_running().await.unwrap().len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(all(test, unix))]
mod private_file_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn every_database_file_left_open_is_closed_before_the_open() {
        let dir = std::env::temp_dir().join(format!("wheel-host-private-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("host.db").display().to_string();
        for suffix in DB_FILES {
            let file = format!("{path}{suffix}");
            std::fs::write(&file, "").unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        }

        make_private(&path, super::super::chmod).unwrap();

        for suffix in DB_FILES {
            let file = format!("{path}{suffix}");
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{file}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn opening_refuses_a_database_whose_mode_did_not_take() {
        let dir = std::env::temp_dir().join(format!("wheel-host-ignored-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("host.db").display().to_string();
        std::fs::write(&path, "").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let error = Store::open_with(&path, |_, _| Ok(()))
            .err()
            .expect("opened a database tenants can read")
            .to_string();

        assert!(error.contains("refusing to start"), "{error}");
        assert!(error.contains(&path), "{error}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn opening_refuses_a_copy_whose_mode_did_not_take() {
        let dir = std::env::temp_dir().join(format!("wheel-host-copy-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("host.db").display().to_string();
        let copy = format!("{path}.bak");
        std::fs::write(&copy, "").unwrap();
        std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o644)).unwrap();

        let error = Store::open_with(&path, |_, _| Ok(()))
            .err()
            .expect("opened beside a copy tenants can read")
            .to_string();

        assert!(error.contains(&copy), "{error}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_symlinked_copy_is_refused_and_its_target_left_alone() {
        let dir = std::env::temp_dir().join(format!("wheel-host-link-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("host.db").display().to_string();
        let target = dir.join("elsewhere");
        std::fs::write(&target, "").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&target, format!("{path}.bak")).unwrap();

        assert!(Store::open(&path).is_err());

        let mode = std::fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644, "chmod followed the link");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Checking the mode afterwards cannot tell this from create-then-chmod, which leaves a window
    /// for a tenant to open the file and keep it open. inotify can: any later chmod is an event.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_new_database_is_created_private_rather_than_narrowed_afterwards() {
        use std::io::Read;
        use std::os::fd::FromRawFd;
        use std::os::unix::ffi::OsStrExt;
        let dir = std::env::temp_dir().join(format!("wheel-host-born-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let watched = std::ffi::CString::new(dir.as_os_str().as_bytes()).unwrap();
        // SAFETY: no pointers; the descriptor is checked and then owned by `events`.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        assert!(fd >= 0, "{}", std::io::Error::last_os_error());
        // SAFETY: `fd` is open and nothing else owns it.
        let mut events = unsafe { std::fs::File::from_raw_fd(fd) };
        // SAFETY: `watched` is a NUL-terminated path that outlives the call.
        let watch = unsafe {
            libc::inotify_add_watch(fd, watched.as_ptr(), libc::IN_CREATE | libc::IN_ATTRIB)
        };
        assert!(watch >= 0, "{}", std::io::Error::last_os_error());

        make_private(
            &dir.join("host.db").display().to_string(),
            super::super::chmod,
        )
        .unwrap();

        let mut buffer = [0u8; 4096];
        let read = events.read(&mut buffer).expect("events");
        let mut seen = 0u32;
        let mut at = 0;
        while at < read {
            let field =
                |i: usize| u32::from_ne_bytes(buffer[at + i..at + i + 4].try_into().unwrap());
            seen |= field(4);
            at += std::mem::size_of::<libc::inotify_event>() + field(12) as usize;
        }
        assert_ne!(seen & libc::IN_CREATE, 0, "the watch saw nothing");
        assert_eq!(
            seen & libc::IN_ATTRIB,
            0,
            "the mode was changed after creation"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_file_left_open_to_others_is_refused_and_named() {
        let dir = std::env::temp_dir().join(format!("wheel-host-exposed-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("host.db").display().to_string();
        for suffix in DB_FILES {
            let file = format!("{path}{suffix}");
            std::fs::write(&file, "").unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();

            let error = refuse_if_exposed(&path).unwrap_err().to_string();
            assert!(error.contains(&file) && error.contains("640"), "{error}");
            std::fs::remove_file(&file).unwrap();
        }
        refuse_if_exposed(&path).expect("nothing left to expose");
        std::fs::remove_dir_all(&dir).ok();
    }
}
