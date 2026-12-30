// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! What root does to a project's data dir before its engine runs, the same for both backends
//! (plan H5/H6): the one-time uid split migration, the layout, and freeing retired slots.
//! The process backend calls it from the host; the docker backend from `wheel-host engine-entry`
//! inside the container.

use std::future::Future;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::host::{layout, migrate, recycle};

/// One project's block and where its files are.
pub struct Block<'a> {
    pub data: &'a Path,
    pub scratch: &'a Path,
    pub proc_root: &'a Path,
    pub base: u32,
    pub stride: u32,
    /// Names the project in log lines.
    pub label: &'a str,
}

impl Block<'_> {
    pub fn ids(&self) -> layout::Ids {
        layout::Ids::for_block(self.base)
    }

    pub fn engine_tmp(&self) -> PathBuf {
        self.data.join(layout::ENGINE_TMP)
    }

    /// Nothing of the block is alive, by any of its uids (plan U1a).
    pub fn ensure_quiet(&self) -> Result<()> {
        match migrate::block_process(self.proc_root, self.base, self.stride)? {
            None => Ok(()),
            Some(pid) => {
                bail!("refusing to migrate: pid {pid} still runs in the project's uid block")
            }
        }
    }

    /// After a refused or timed-out `--migrate-uids`, before the hold is recorded: a grandchild
    /// that left the killed process group with `setsid` would otherwise go on writing the data
    /// dir while the project is held (adversary ST-1). Ended by uid, as at a start. One that
    /// survives is logged; the next start's own end of the block refuses beside it.
    fn end_after_refusal(&self) {
        #[cfg(target_os = "linux")]
        if let Err(e) = crate::host::blocking(|| {
            crate::host::as_uid::end_block(
                self.proc_root,
                self.base,
                self.stride,
                std::time::Duration::from_secs(2),
            )
        }) {
            tracing::error!(project = %self.label, error = %format!("{e:#}"), "a process of the block outlived the refused migration");
        }
    }

    /// Brings a dir from before the uid split to its layout, once (plan Mechanism 11). The engine
    /// says which node owns what (`run_migrate_uids` runs `wheel-engine --migrate-uids` as the
    /// block's engine); root checks that answer, and the tree, while nothing of the block is
    /// alive. A dir that never had a database has no owners to find. A missing or marked dir is
    /// left alone. `run_migrate_uids(true)` is the engine's read-only `--check`, run first once
    /// the block is proven quiet, before anything is changed: a board the split cannot place
    /// refuses here, whole.
    /// `recorded` is root's own record that the dir was migrated (host.db); the in-dir marker
    /// only counts when it is root's single-link file. `explicit` is a start someone asked for
    /// (the host's start or restart route), the only kind that retries a refused migration (U4).
    /// The back-off record lives in the data dir ([`backoff::RECORD`]): the docker backend's
    /// only place, a named residual since the engine owns that dir and can delete it. The
    /// process backend keeps it in host.db ([`Self::migrate_with_backoff`]).
    pub async fn migrate_if_needed<F, Fut>(
        &self,
        recorded: bool,
        explicit: bool,
        run_migrate_uids: F,
    ) -> Result<()>
    where
        F: Fn(bool) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let data = self.data;
        let persist = |r: Option<backoff::Record>| {
            let done = match r {
                Some(r) => backoff::write(data, &r),
                None => {
                    backoff::clear(data);
                    Ok(())
                }
            };
            std::future::ready(done)
        };
        let keep = |s: Option<snapshot::Snapshot>| {
            let done = match s {
                Some(s) => snapshot::write(data, &s),
                None => {
                    snapshot::clear(data);
                    Ok(())
                }
            };
            std::future::ready(done)
        };
        let records = Records {
            prior: backoff::read(data),
            persist,
            snapshot: snapshot::read(data),
            keep,
        };
        self.migrate_with_backoff(recorded, explicit, records, run_migrate_uids)
            .await
    }

    /// [`Self::migrate_if_needed`] with the migration's records kept wherever the caller keeps
    /// them ([`Records`]).
    pub async fn migrate_with_backoff<F, Fut, P, PFut, K, KFut>(
        &self,
        recorded: bool,
        explicit: bool,
        records: Records<P, K>,
        run_migrate_uids: F,
    ) -> Result<()>
    where
        F: Fn(bool) -> Fut,
        Fut: Future<Output = Result<()>>,
        P: Fn(Option<backoff::Record>) -> PFut,
        PFut: Future<Output = Result<()>>,
        K: Fn(Option<snapshot::Snapshot>) -> KFut,
        KFut: Future<Output = Result<()>>,
    {
        let Records {
            prior,
            persist,
            snapshot,
            keep,
        } = records;
        let data = self.data;
        if recorded || std::fs::symlink_metadata(data).is_err() || migrate::is_marked(data)? {
            return Ok(());
        }
        let has_db = std::fs::symlink_metadata(data.join("wheel.db")).is_ok();
        let now = unix_now();
        if let Some(held) = backoff::holds_in(prior.as_ref(), explicit, now) {
            bail!("refusing to start: {held}");
        }
        let refused = |e: anyhow::Error| {
            let next = backoff::refusal(prior.as_ref(), &e, now);
            let persisted = next.map(|r| persist(Some(r)));
            async move {
                match persisted {
                    None => e,
                    Some(p) => match p.await {
                        Ok(()) => {
                            e.context("held: no migration of this project until an explicit start")
                        }
                        Err(w) => e.context(format!("could not record the refusal: {w:#}")),
                    },
                }
            }
        };
        // Before the check as well: a live process of the block could swap wheel.db-wal between
        // the engine's lstat and its open. The start path has ended the block by then.
        self.ensure_quiet()?;
        if has_db {
            if let Err(e) = run_migrate_uids(true).await {
                self.end_after_refusal();
                return Err(refused(e).await);
            }
        }
        self.ensure_quiet()?;
        // Only once nothing of the block runs, so no live agent can grow what is measured
        // (adversary 4 on ef07aaa7).
        crate::host::blocking(|| self.check_space())?;
        // Once per migration, stored before the engine's step changes anything: a retry after a
        // host crash between that step and root's reuses it, so the stores the first run made are
        // never mistaken for plants that were already there (E1, sdk's ruling).
        let (repos_before, quarantines_before) = self.snapshot(snapshot, &keep).await?.sets();
        if has_db {
            layout::ensure_dir(&self.engine_tmp(), self.base, self.base, 0o700)?;
            if let Err(e) = run_migrate_uids(false).await {
                self.end_after_refusal();
                return Err(refused(e).await);
            }
            self.ensure_quiet()?;
        }
        crate::host::blocking(|| self.split(has_db, repos_before, quarantines_before))?;
        persist(None).await?;
        // Migrated either way: a snapshot left behind is never read again.
        if let Err(e) = keep(None).await {
            tracing::warn!(project = %self.label, error = %format!("{e:#}"), "could not clear the pre-migration snapshot");
        }
        Ok(())
    }

    /// The snapshot an earlier attempt stored, or one taken now and stored (durably, by `keep`)
    /// before it is returned.
    pub(crate) async fn snapshot<K, KFut>(
        &self,
        stored: Option<snapshot::Snapshot>,
        keep: &K,
    ) -> Result<snapshot::Snapshot>
    where
        K: Fn(Option<snapshot::Snapshot>) -> KFut,
        KFut: Future<Output = Result<()>>,
    {
        if let Some(s) = stored {
            return Ok(s);
        }
        let s = crate::host::blocking(|| snapshot::Snapshot::take(self.data))?;
        keep(Some(s.clone()))
            .await
            .context("refusing to migrate: could not store the pre-migration snapshot")?;
        Ok(s)
    }

    fn check_space(&self) -> Result<()> {
        let data = self.data;
        let needed = migrate::space_needed(data)?;
        let free = crate::host::disk::space(data)?.free_bytes;
        if free < needed {
            bail!("refusing to start: migration_disk_low: the uid split migration needs {needed} bytes free on the data volume and {free} are");
        }
        Ok(())
    }

    /// The migration's own steps, once the engine has written its manifest: all of it blocking
    /// file work and `rm` children, so the async caller runs it off its worker (adversary L14).
    fn split(
        &self,
        has_db: bool,
        repos_before: std::collections::HashSet<(u64, u64)>,
        quarantines_before: std::collections::HashSet<(u64, u64)>,
    ) -> Result<()> {
        let data = self.data;
        let mut owner = migrate::Kernel;
        let mut mig = migrate::Migration::new(data, self.ids(), &mut owner)?
            .with_repos_before(repos_before)
            .with_quarantines_before(quarantines_before);
        let manifest = if has_db {
            mig.manifest()?
        } else {
            migrate::Manifest::empty(self.base)
        };
        let applied = mig.apply(&manifest);
        for note in &mig.notes {
            tracing::warn!(project = %self.label, "uid split migration: {note}");
        }
        applied.context("refusing to start: the uid split migration failed")?;
        // The old scratch was the engine uid's and may hold gigabytes of build output: it is
        // deleted as that uid. Owned by anyone else, it is quarantined whole. The layout step
        // makes the split one.
        let ids = self.ids();
        match retire_old_scratch(self.scratch, (ids.engine_uid, ids.engine_gid))? {
            OldScratch::Absent => {}
            OldScratch::Removed => {
                tracing::info!(project = %self.label, "removed the old scratch as the engine uid")
            }
            OldScratch::Held(hold) => tracing::warn!(
                project = %self.label, held = %hold.display(),
                "the old scratch is set aside but not yet deleted; the next host boot finishes it"
            ),
            OldScratch::Quarantined(aside) => tracing::warn!(
                project = %self.label, quarantine = %aside.display(),
                "quarantined an old scratch the engine uid does not own"
            ),
        }
        tracing::warn!(
            project = %self.label,
            "migrated to the uid split: every agent could read every other agent's credentials \
             before it, so re-issue the OAuth and API credentials in creds/ and rotate vault values"
        );
        Ok(())
    }

    /// The layout under the data dir and the scratch root, then the split marker on a dir that
    /// has none (a new one). Refuses a dir from before the split: that is the migration's.
    pub fn ensure_layout(&self) -> Result<()> {
        let ids = self.ids();
        layout::ensure(self.data, ids)?;
        migrate::check_engine_files(self.data, ids.engine_uid)?;
        if !migrate::is_marked(self.data)? {
            let fd = migrate::open_dir(self.data)?;
            migrate::write_marker(std::os::fd::AsFd::as_fd(&fd), &mut migrate::Kernel)?;
        }
        layout::ensure_scratch(self.scratch, ids)
    }

    /// Frees the slots of deleted nodes once nothing of theirs is left (H6). Runs after the layout
    /// is in place and before the engine, which reads the freed list at boot. Never refuses the
    /// start (adversary M4): a slot that cannot be recycled, or a retired list that cannot be read
    /// or answered, frees nothing, so every such slot stays retired and the engine never reissues
    /// it. Each slot's own failure is a note; anything else is logged here.
    pub fn recycle_retired(&self) -> Result<()> {
        if let Err(e) = self.try_recycle_retired() {
            tracing::error!(project = %self.label, error = %format_args!("{e:#}"), "slot recycle freed nothing; every retired slot stays retired");
        }
        Ok(())
    }

    fn try_recycle_retired(&self) -> Result<()> {
        let ids = self.ids();
        let Some(retired) = recycle::read(self.data, ids)? else {
            return Ok(());
        };
        let places = recycle::Places {
            data_dir: self.data,
            scratch: self.scratch,
            proc_root: self.proc_root,
            temp: recycle::SHARED_TEMP.map(PathBuf::from).to_vec(),
            sysvipc: self.proc_root.join("sysvipc"),
        };
        let mut notes = Vec::new();
        let freed = recycle::recycle(&places, &retired, ids, &mut migrate::Kernel, &mut notes);
        for note in &notes {
            tracing::warn!(project = %self.label, "slot recycle: {note}");
        }
        let freed = freed.context("recycling retired slots")?;
        tracing::info!(project = %self.label, ?freed, "recycled retired slots");
        Ok(())
    }
}

/// Where a backend keeps a project's migration records, all root's own: the back-off as it stands
/// (`prior`) and `persist` to store a new one (`Some`) or clear it (`None`, after a migration went
/// through); the pre-migration snapshot, if an earlier attempt stored one, and `keep` to store or
/// clear it. A store must be durable before it returns: the engine's step runs after it.
pub struct Records<P, K> {
    pub prior: Option<backoff::Record>,
    pub persist: P,
    pub snapshot: Option<snapshot::Snapshot>,
    pub keep: K,
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Holding back a board the split cannot place (plan U4). Every attempt copies each node's git
/// store again, so once the engine refuses with `migration_workspace_failed` the project is never
/// migrated again on its own: a reconcile, docker's restart policy or any other start nobody asked
/// for is refused at once with the recorded reason. Only an explicit start retries, and not within
/// [`backoff::DEBOUNCE_SECS`] of the last refusal, so a double submit or the API's own retry of
/// that start does not run the copies twice. The record is root's single-link file in the data
/// dir; no process of the block is alive while the project is held, and a record anyone else made
/// is ignored.
pub(crate) mod backoff {
    use std::path::Path;

    use anyhow::Result;
    use serde::{Deserialize, Serialize};

    use crate::host::migrate;

    pub const RECORD: &str = ".uid-split-refused";
    /// What an engine refusal says when the board's workspaces cannot be split.
    pub const WORKSPACE_FAILED: &str = "migration_workspace_failed";
    /// What the host says when the migration ran past its timeout and was killed.
    pub const TIMED_OUT: &str = "migration_timeout";
    pub const DEBOUNCE_SECS: u64 = 30;
    pub const DEBOUNCE_CAP_SECS: u64 = 1800;
    const REASON_MAX: usize = 2048;
    const RECORD_MAX: i64 = 8192;

    /// A refusal the host holds back, classified from the engine's own refusal code or the
    /// host's own timeout, never by searching the text: that text quotes names agents chose.
    #[derive(Debug)]
    pub struct Holdable {
        pub code: &'static str,
        pub message: String,
    }

    impl std::fmt::Display for Holdable {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.message)
        }
    }

    impl std::error::Error for Holdable {}

    /// The code the engine put first in its refusal line on stderr, if it is one the host holds.
    /// The first such line is the engine's own: what it logs goes to stdout, and the names
    /// quoted in the refusal (even with a newline in them) all come after its code.
    pub fn engine_code(stderr: &str) -> Option<&'static str> {
        const PREFIXES: [&str; 2] = [
            "wheel-engine: migration refused: ",
            "wheel-engine: migration would be refused: ",
        ];
        let rest = stderr
            .lines()
            .find_map(|l| PREFIXES.iter().find_map(|p| l.strip_prefix(p)))?;
        rest.strip_prefix(WORKSPACE_FAILED)
            .filter(|r| r.starts_with(':'))
            .map(|_| WORKSPACE_FAILED)
    }

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    pub struct Record {
        pub refusals: u32,
        /// When the last refusal was recorded, unix seconds.
        pub at: u64,
        #[serde(default)]
        pub code: String,
        /// One line, control characters escaped: it is shown on the project's status.
        pub reason: String,
    }

    impl std::fmt::Display for Record {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            let code = if self.code == TIMED_OUT {
                TIMED_OUT
            } else {
                WORKSPACE_FAILED
            };
            write!(
                f,
                "{code}: the uid split migration refused {} time(s), last at {} (unix); \
                 it runs again only on an explicit start: {}",
                self.refusals, self.at, self.reason
            )
        }
    }

    /// The record, if root wrote it.
    pub fn read(data: &Path) -> Option<Record> {
        super::root_file::read(data, RECORD, RECORD_MAX)
    }

    #[cfg(test)]
    /// The refusal that keeps this start from migrating, if any: every one that is not explicit,
    /// and an explicit one within the debounce of the last refusal.
    pub fn holds(data: &Path, explicit: bool, now: u64) -> Option<Record> {
        holds_in(read(data).as_ref(), explicit, now)
    }

    /// How long after a refusal an explicit start is still held: [`DEBOUNCE_SECS`] after the
    /// first, doubling with each refusal after it up to [`DEBOUNCE_CAP_SECS`], so a tenant
    /// scripting the start route cannot make the shared host re-copy every store twice a minute
    /// (adversary U4-L4, sdk's ruling). A migration that goes through drops the record, and with
    /// it the count.
    pub fn debounce(refusals: u32) -> u64 {
        let doublings = refusals.saturating_sub(1).min(16);
        DEBOUNCE_SECS
            .saturating_mul(1 << doublings)
            .min(DEBOUNCE_CAP_SECS)
    }

    /// [`holds`], for a record kept anywhere.
    pub fn holds_in(prior: Option<&Record>, explicit: bool, now: u64) -> Option<Record> {
        prior
            .filter(|r| !explicit || now < r.at.saturating_add(debounce(r.refusals)))
            .cloned()
    }

    /// The record a refusal from the engine's migration leaves: a workspace failure or a timeout
    /// is held; anything else (`None`) passes through as it was.
    pub fn refusal(prior: Option<&Record>, e: &anyhow::Error, now: u64) -> Option<Record> {
        let code = e.chain().find_map(|c| c.downcast_ref::<Holdable>())?.code;
        let reason: Vec<String> = format!("{e:#}").lines().map(migrate::inert).collect();
        Some(Record {
            refusals: prior.map_or(0, |r| r.refusals).saturating_add(1),
            at: now,
            code: code.to_string(),
            reason: reason.join(" | ").chars().take(REASON_MAX).collect(),
        })
    }

    #[cfg(test)]
    /// Records a refusal in the data dir, as the docker path does through `migrate_if_needed`.
    pub fn on_refusal(data: &Path, e: anyhow::Error, now: u64) -> anyhow::Error {
        let Some(record) = refusal(read(data).as_ref(), &e, now) else {
            return e;
        };
        match write(data, &record) {
            Ok(()) => e.context("held: no migration of this project until an explicit start"),
            Err(w) => e.context(format!("could not record the refusal: {w:#}")),
        }
    }

    /// A migration that went through.
    pub fn clear(data: &Path) {
        super::root_file::clear(data, RECORD);
    }

    pub fn write(data: &Path, record: &Record) -> Result<()> {
        super::root_file::write(data, RECORD, record)
    }
}

/// A record root keeps in a data dir it does not own: one JSON file, root's own and single-link.
/// The engine owns the dir, so it can delete the file but never forge one; each user of this says
/// what a deleted record costs.
pub(crate) mod root_file {
    use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
    use std::path::Path;

    use anyhow::Result;
    use serde::{de::DeserializeOwned, Serialize};

    use crate::host::migrate;

    /// The record at `name`, if root wrote it: a regular single-link file this process's uid owns,
    /// at most `max` bytes, that parses.
    pub fn read<T: DeserializeOwned>(data: &Path, name: &str, max: i64) -> Option<T> {
        let dir = migrate::open_dir(data).ok()?;
        let fd = migrate::open_nofollow(dir.as_fd(), name).ok()??;
        let st = migrate::fstat(fd.as_fd()).ok()?;
        // SAFETY: no arguments, cannot fail.
        let me = unsafe { libc::geteuid() };
        if migrate::kind(&st) != libc::S_IFREG
            || st.st_nlink != 1
            || st.st_uid != me
            || st.st_size > max
        {
            return None;
        }
        serde_json::from_reader(std::fs::File::from(fd)).ok()
    }

    pub fn clear(data: &Path, name: &str) {
        if let Ok(dir) = migrate::open_dir(data) {
            if let Ok(name) = migrate::cstr(name) {
                // SAFETY: valid fd and name; unlinks the name, never follows it.
                unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) };
            }
        }
    }

    /// Written under a fresh name, synced, then renamed over `name`, and the dir synced.
    pub fn write<T: Serialize>(data: &Path, name: &str, record: &T) -> Result<()> {
        let dir = migrate::open_dir(data)?;
        let staged = migrate::cstr(&format!("{name}.{}", uuid::Uuid::new_v4().simple()))?;
        // SAFETY: valid fd and name; O_EXCL with O_NOFOLLOW never opens anything already there.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                staged.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600,
            )
        };
        if fd < 0 {
            return Err(migrate::last_os(format!("writing {name}")));
        }
        // SAFETY: just opened.
        let file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        std::io::Write::write_all(&mut &file, serde_json::to_string(record)?.as_bytes())?;
        file.sync_all()?;
        let target = migrate::cstr(name)?;
        // SAFETY: valid fd and names; rename replaces whatever is at the name, never follows it.
        if unsafe {
            libc::renameat(
                dir.as_raw_fd(),
                staged.as_ptr(),
                dir.as_raw_fd(),
                target.as_ptr(),
            )
        } != 0
        {
            let e = migrate::last_os(format!("placing {name}"));
            // SAFETY: valid fd and name.
            unsafe { libc::unlinkat(dir.as_raw_fd(), staged.as_ptr(), 0) };
            return Err(e);
        }
        // SAFETY: valid fd; makes the rename itself durable.
        if unsafe { libc::fsync(dir.as_raw_fd()) } != 0 {
            return Err(migrate::last_os(format!("syncing the dir of {name}")));
        }
        Ok(())
    }
}

/// What was in the data dir before the engine's first `--migrate-uids` run, by (dev, ino): the
/// `repos/` children and the top-level quarantines (adversary E1). Taken once per migration and
/// kept until the whole migration is through, so a retry after a host crash between the engine's
/// step and root's never counts the stores that first run made as already there.
pub(crate) mod snapshot {
    use std::collections::HashSet;
    use std::path::Path;

    use anyhow::Result;
    use serde::{Deserialize, Serialize};

    use crate::host::migrate;

    pub const RECORD: &str = ".uid-split-snapshot";
    /// Entries by (dev, ino).
    pub type Inodes = HashSet<(u64, u64)>;
    const RECORD_MAX: i64 = 64 << 20;

    #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Snapshot {
        pub repos: Vec<(u64, u64)>,
        pub quarantines: Vec<(u64, u64)>,
    }

    impl Snapshot {
        pub fn take(data: &Path) -> Result<Self> {
            let mut repos: Vec<_> = migrate::repos_snapshot(data)?.into_iter().collect();
            let mut quarantines: Vec<_> =
                migrate::quarantines_snapshot(data)?.into_iter().collect();
            repos.sort_unstable();
            quarantines.sort_unstable();
            Ok(Self { repos, quarantines })
        }

        pub fn sets(self) -> (Inodes, Inodes) {
            (
                self.repos.into_iter().collect(),
                self.quarantines.into_iter().collect(),
            )
        }
    }

    /// The snapshot, if root wrote it. The engine can delete the file (its dir), never forge it:
    /// a deleted one is taken again, which only ever quarantines more.
    pub fn read(data: &Path) -> Option<Snapshot> {
        super::root_file::read(data, RECORD, RECORD_MAX)
    }

    pub fn write(data: &Path, snapshot: &Snapshot) -> Result<()> {
        super::root_file::write(data, RECORD, snapshot)
    }

    pub fn clear(data: &Path) {
        super::root_file::clear(data, RECORD);
    }
}

/// How much of a failed `--migrate-uids --check` report goes into the refusal.
const CHECK_REPORT_MAX: usize = 4096;

/// A `--migrate-uids` run's exit as the start's outcome. A failed `--check` carries its whole
/// report (capped); a failed migration its last line.
/// The error for a migration killed at its timeout; [`backoff`] holds the project on it, so no
/// start redoes the copies until someone asks.
pub(crate) fn migration_timed_out(limit: std::time::Duration, check: bool) -> anyhow::Error {
    let what = if check {
        "wheel-engine --migrate-uids --check"
    } else {
        "wheel-engine --migrate-uids"
    };
    anyhow::Error::new(backoff::Holdable {
        code: backoff::TIMED_OUT,
        message: format!(
            "refusing to start: {}: {what} did not finish within {} s and was killed with its \
             process group (raise WHEEL_MIGRATE_TIMEOUT_SECS for a large board)",
            backoff::TIMED_OUT,
            limit.as_secs()
        ),
    })
}

/// Runs `cmd` in its own process group, at most `limit`. Past it, the whole group is killed (a
/// copy the engine started must not outlive it) and the error is [`migration_timed_out`].
pub(crate) fn run_bounded(
    cmd: std::process::Command,
    limit: std::time::Duration,
    check: bool,
) -> Result<std::process::Output> {
    migrate::output_within(cmd, limit)
        .context("running wheel-engine --migrate-uids")?
        .ok_or_else(|| migration_timed_out(limit, check))
}

pub(crate) fn migrate_outcome(
    status: std::process::ExitStatus,
    stderr: &[u8],
    check: bool,
) -> Result<()> {
    if status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(stderr);
    let message = outcome_message(status, &stderr, check);
    match backoff::engine_code(&stderr) {
        Some(code) => Err(anyhow::Error::new(backoff::Holdable { code, message })),
        None => Err(anyhow::anyhow!(message)),
    }
}

fn outcome_message(status: std::process::ExitStatus, stderr: &str, check: bool) -> String {
    if check {
        let report: String = stderr.chars().take(CHECK_REPORT_MAX).collect();
        let report: Vec<String> = report
            .trim_end()
            .lines()
            .map(|l| format!("  | {}", migrate::inert(l)))
            .collect();
        return format!("refusing to start: the uid split cannot place this board (wheel-engine --migrate-uids --check exited with {status}):\n{}", report.join("\n"));
    }
    format!(
        "refusing to start: wheel-engine --migrate-uids exited with {status}: {}",
        migrate::inert(stderr.lines().last().unwrap_or(""))
    )
}

enum OldScratch {
    Absent,
    Removed,
    /// Moved into its holding dir, but `rm` failed there: out of the project's way, not gone.
    Held(PathBuf),
    Quarantined(PathBuf),
}

/// The pre-split `S`. A real directory owned by `engine` is renamed into a fresh `engine`-owned
/// 0700 dir beside it (so the engine uid can unlink it there, under root's 0711 scratch root)
/// and deleted there by `rm --one-file-system` as `engine`; root never walks it. In the start,
/// not a background thread: the docker entry execs the engine right after. The holding dir is
/// named like a boot reset, so a delete cut short by a crash is finished at the next host boot. Anything else at that name is quarantined whole, never walked.
fn retire_old_scratch(scratch: &Path, engine: (u32, u32)) -> Result<OldScratch> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;
    let (Some(parent), Some(name)) = (scratch.parent(), scratch.file_name()) else {
        anyhow::bail!("{} has no parent", scratch.display());
    };
    let Ok(meta) = std::fs::symlink_metadata(scratch) else {
        return Ok(OldScratch::Absent);
    };
    let parent_fd = migrate::open_dir(parent)?;
    let name = migrate::cstr(name.to_str().context("the scratch dir is not utf-8")?)?;
    if !meta.file_type().is_dir() || meta.uid() != engine.0 {
        // SAFETY: no arguments, cannot fail. Root in production; the caller in a test.
        let me = unsafe { libc::geteuid() };
        let aside = migrate::move_aside(parent_fd.as_fd(), &name, &mut migrate::Kernel, me)?;
        return Ok(OldScratch::Quarantined(parent.join(aside)));
    }
    let hold = format!("{}{}", migrate::RESET_PREFIX, uuid::Uuid::new_v4().simple());
    let hold_c = migrate::cstr(&hold)?;
    // SAFETY: valid fd and name.
    if unsafe { libc::mkdirat(parent_fd.as_raw_fd(), hold_c.as_ptr(), 0o700) } != 0 {
        return Err(migrate::last_os("making the old scratch's holding dir"));
    }
    let hold_fd = migrate::open_dir_at(parent_fd.as_fd(), &hold_c)?;
    migrate::Chown::chown(
        &mut migrate::Kernel,
        hold_fd.as_fd(),
        None,
        engine.0,
        engine.1,
    )?;
    migrate::fchmod(hold_fd.as_fd(), 0o700)?;
    // SAFETY: valid fds and names; the rename moves a link as itself, and never replaces.
    let rc = unsafe {
        libc::renameat2(
            parent_fd.as_raw_fd(),
            name.as_ptr(),
            hold_fd.as_raw_fd(),
            name.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc != 0 {
        return Err(migrate::last_os("moving the old scratch aside"));
    }
    // A failed delete never fails the start: the migration has already run, and the holding
    // dir is out of every project's way until the next boot finishes it.
    if let Err(e) = migrate::rm_at(hold_fd.as_fd(), &name, Some(engine)) {
        tracing::error!(error = ?e, held = %hold, "could not remove the old scratch; the next boot finishes it");
        return Ok(OldScratch::Held(parent.join(&hold)));
    }
    // SAFETY: valid fd and name; rmdir removes only an empty dir.
    unsafe { libc::unlinkat(parent_fd.as_raw_fd(), hold_c.as_ptr(), libc::AT_REMOVEDIR) };
    Ok(OldScratch::Removed)
}

#[cfg(test)]
mod quarantine_tests {
    use super::*;

    fn sh(script: &str) -> std::process::Command {
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", script]);
        cmd
    }

    #[test]
    fn a_migration_past_its_timeout_is_killed_with_everything_it_started() {
        let dir = std::env::temp_dir().join(format!("wheel-prep-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pidfile = dir.join("copier");
        let started = std::time::Instant::now();
        let err = run_bounded(
            sh(&format!(
                "sleep 60 & echo $! > {}; sleep 60",
                pidfile.display()
            )),
            std::time::Duration::from_secs(1),
            false,
        )
        .unwrap_err();
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
        let text = format!("{err:#}");
        assert!(text.contains(backoff::TIMED_OUT), "{text}");
        assert!(text.contains("WHEEL_MIGRATE_TIMEOUT_SECS"), "{text}");
        let copier: libc::pid_t = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let gone = (0..200).any(|_| {
            // SAFETY: signal 0 only checks for existence.
            let dead = unsafe { libc::kill(copier, 0) } != 0;
            std::thread::sleep(std::time::Duration::from_millis(10));
            dead
        });
        assert!(gone, "the migration's own child outlived the timeout");

        let out = run_bounded(
            sh("echo done >&2"),
            std::time::Duration::from_secs(10),
            true,
        )
        .unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stderr).trim(), "done");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_timed_out_migration_is_held_until_an_explicit_start() {
        let dir = std::env::temp_dir().join(format!("wheel-prep-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let e = migration_timed_out(std::time::Duration::from_secs(1800), false);
        let e = backoff::on_refusal(&dir, e, 1000);
        assert!(format!("{e:#}").contains("held"), "{e:#}");
        let held = backoff::holds(&dir, false, 5000).expect("held on a reconcile");
        assert!(held.to_string().starts_with(backoff::TIMED_OUT), "{held}");
        assert!(backoff::holds(&dir, true, 1000 + backoff::DEBOUNCE_SECS).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn workspace_failed(message: &str) -> anyhow::Error {
        anyhow::Error::new(backoff::Holdable {
            code: backoff::WORKSPACE_FAILED,
            message: message.to_string(),
        })
    }

    #[test]
    fn only_the_engines_own_code_holds_a_project_and_the_reason_is_one_inert_line() {
        use std::os::unix::process::ExitStatusExt;
        let failed = std::process::ExitStatus::from_raw(1 << 8);
        let held = |stderr: &[u8], check: bool| {
            let e = migrate_outcome(failed, stderr, check).unwrap_err();
            backoff::refusal(None, &e, 7)
        };
        let real = b"wheel-engine: migration refused: migration_workspace_failed: copying the store behind ws/a: busy\n";
        let rec = held(&real[..], false).expect("the engine's own code is held");
        assert_eq!(rec.code, backoff::WORKSPACE_FAILED);
        let check =
            b"wheel-engine: migration would be refused: migration_workspace_failed: ws/a\nnode b\n";
        assert!(held(&check[..], true).is_some());

        let named = b"wheel-engine: migration refused: pid 9 still runs in ws/migration_workspace_failed: x\n";
        assert!(
            held(&named[..], false).is_none(),
            "a name that quotes the code"
        );
        let forged = b"wheel-engine: migration refused: giving node a uid: bad name \"x\nwheel-engine: migration refused: migration_workspace_failed: y\"\n";
        assert!(
            held(&forged[..], false).is_none(),
            "a second refusal line inside a name"
        );
        assert!(held(&b"migration_workspace_failed: bare\n"[..], false).is_none());
        assert!(
            backoff::refusal(None, &anyhow::anyhow!("migration_workspace_failed: x"), 7).is_none(),
            "an untyped error is never held, whatever its text"
        );

        let messy = workspace_failed("migration_workspace_failed: a\x1b[2J\rb\nINFO forged line\0");
        let rec = backoff::refusal(None, &messy.context("outer"), 7).unwrap();
        assert!(!rec.reason.contains('\n'), "{:?}", rec.reason);
        assert!(
            !rec.reason.chars().any(char::is_control),
            "{:?}",
            rec.reason
        );
        assert!(
            rec.reason.contains("\\u{1b}[2J\\rb | INFO forged line"),
            "{:?}",
            rec.reason
        );
        assert!(rec.to_string().starts_with(backoff::WORKSPACE_FAILED));
        let timed = backoff::refusal(
            None,
            &migration_timed_out(std::time::Duration::from_secs(9), true),
            7,
        )
        .unwrap();
        assert!(timed.to_string().starts_with(backoff::TIMED_OUT), "{timed}");
    }

    fn me() -> (u32, u32) {
        // SAFETY: no arguments, cannot fail.
        unsafe { (libc::geteuid(), libc::getegid()) }
    }

    #[test]
    fn the_engines_old_scratch_is_deleted_as_its_owner_and_leaves_nothing() {
        let root = std::env::temp_dir().join(format!("wheel-prep-{}", uuid::Uuid::new_v4()));
        let s = root.join("20000");
        std::fs::create_dir_all(s.join("target/debug")).unwrap();
        std::fs::write(s.join("target/debug/big"), "x").unwrap();
        std::os::unix::fs::symlink("/etc", s.join("planted")).unwrap();
        assert!(matches!(
            retire_old_scratch(&s, me()).unwrap(),
            OldScratch::Removed
        ));
        assert!(!s.exists());
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0, "nothing left");
        assert!(std::path::Path::new("/etc").exists());
        assert!(matches!(
            retire_old_scratch(&s, me()).unwrap(),
            OldScratch::Absent
        ));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A delete that fails is reported as held, not removed (adversary nit on 233463c5).
    #[test]
    fn an_old_scratch_whose_delete_fails_is_reported_held_not_removed() {
        if me().0 == 0 {
            return; // root's rm ignores the mode that makes it fail here
        }
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("wheel-prep-{}", uuid::Uuid::new_v4()));
        let s = root.join("20000");
        std::fs::create_dir_all(s.join("locked")).unwrap();
        std::fs::write(s.join("locked/f"), "x").unwrap();
        std::fs::set_permissions(s.join("locked"), std::fs::Permissions::from_mode(0o500)).unwrap();
        let OldScratch::Held(hold) = retire_old_scratch(&s, me()).unwrap() else {
            panic!("not reported as held");
        };
        assert!(!s.exists(), "moved out of the project's way");
        let locked = hold.join("20000/locked");
        assert!(locked.join("f").exists());
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_old_scratch_the_engine_uid_does_not_own_is_moved_aside_whole_and_never_walked() {
        let root = std::env::temp_dir().join(format!("wheel-prep-{}", uuid::Uuid::new_v4()));
        let s = root.join("20000");
        std::fs::create_dir_all(s.join("deep")).unwrap();
        std::os::unix::fs::symlink("/etc", s.join("deep/planted")).unwrap();
        let other = (me().0 + 1, me().1);
        let OldScratch::Quarantined(aside) = retire_old_scratch(&s, other).unwrap() else {
            panic!("someone else's scratch is quarantined");
        };
        assert!(!s.exists());
        assert!(std::fs::symlink_metadata(aside.join("deep/planted"))
            .unwrap()
            .file_type()
            .is_symlink());
        use std::os::unix::fs::MetadataExt;
        assert_eq!(std::fs::metadata(&aside).unwrap().mode() & 0o7777, 0o700);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_read_only_check_runs_only_on_a_quiet_block_and_a_refusal_stops_everything() {
        let root = std::env::temp_dir().join(format!("wheel-prep-{}", uuid::Uuid::new_v4()));
        let (data, scratch, proc_root) = (root.join("p"), root.join("s"), root.join("proc"));
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&proc_root).unwrap();
        std::fs::write(data.join("wheel.db"), "db").unwrap();
        let base = 40_000;
        std::fs::create_dir(proc_root.join("9")).unwrap();
        std::fs::write(
            proc_root.join("9/status"),
            format!("State:\tS\nUid:\t{base}\t{base}\t{base}\t{base}\n"),
        )
        .unwrap();
        let block = Block {
            data: &data,
            scratch: &scratch,
            proc_root: &proc_root,
            base,
            stride: 64,
            label: "t",
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let calls = std::cell::RefCell::new(Vec::new());
        assert!(rt
            .block_on(block.migrate_if_needed(true, false, |_| async {
                anyhow::bail!("a recorded split never migrates again")
            }))
            .is_ok());
        let busy = rt.block_on(block.migrate_if_needed(false, false, |check| {
            calls.borrow_mut().push(check);
            async { Ok(()) }
        }));
        assert!(busy.unwrap_err().to_string().contains("pid 9"));
        assert!(
            calls.borrow().is_empty(),
            "no check while anything of the block is alive"
        );

        std::fs::remove_dir_all(proc_root.join("9")).unwrap();
        let refused = rt.block_on(block.migrate_if_needed(false, false, |check| {
            calls.borrow_mut().push(check);
            async { anyhow::bail!("node x does not fit") }
        }));
        assert!(refused.is_err());
        assert_eq!(*calls.borrow(), [true], "only the check ran");
        assert!(
            !data.join(layout::ENGINE_TMP).exists(),
            "nothing was changed"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// E1 across a host crash: the snapshot is stored before the engine's step runs, and an
    /// attempt after one whose host step never finished reuses it rather than taking it again, so
    /// the stores the first run made never count as already there.
    #[test]
    fn the_pre_migration_snapshot_is_stored_before_the_engines_step_and_reused_after_a_crash() {
        use std::os::unix::fs::MetadataExt;
        let root = std::env::temp_dir().join(format!("wheel-prep-{}", uuid::Uuid::new_v4()));
        let (data, scratch, proc_root) = (root.join("p"), root.join("s"), root.join("proc"));
        std::fs::create_dir_all(data.join("repos/planted")).unwrap();
        std::fs::create_dir_all(&proc_root).unwrap();
        std::fs::write(data.join("wheel.db"), "db").unwrap();
        let id_of = |p: &Path| {
            let m = std::fs::symlink_metadata(p).unwrap();
            (m.dev(), m.ino())
        };
        let planted = id_of(&data.join("repos/planted"));
        if me().0 != me().1 {
            // engine-tmp is made base:base, and the block here is this process's own uid.
            eprintln!("skipped: needs uid == gid, or root");
            std::fs::remove_dir_all(&root).unwrap();
            return;
        }
        let block = Block {
            data: &data,
            scratch: &scratch,
            proc_root: &proc_root,
            base: me().0,
            stride: 64,
            label: "t",
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let stored = std::cell::RefCell::new(None::<snapshot::Snapshot>);
        let stores = std::cell::Cell::new(0);
        let attempt = |prior: Option<snapshot::Snapshot>| {
            let records = Records {
                prior: None,
                persist: |_| async { Ok(()) },
                snapshot: prior,
                keep: |s: Option<snapshot::Snapshot>| {
                    if s.is_some() {
                        stores.set(stores.get() + 1);
                    }
                    *stored.borrow_mut() = s;
                    async { Ok(()) }
                },
            };
            rt.block_on(block.migrate_with_backoff(false, false, records, |check| {
                if !check {
                    assert!(
                        stored.borrow().is_some(),
                        "the snapshot is kept before the engine changes anything"
                    );
                    std::fs::create_dir_all(data.join("repos/run1")).unwrap();
                }
                async { Ok(()) }
            }))
        };
        // The engine's step went through; root's did not (no manifest stands in for the crash).
        assert!(attempt(None).is_err());
        let first = stored
            .borrow()
            .clone()
            .expect("kept: the migration is not through");
        let run1 = id_of(&data.join("repos/run1"));
        assert!(
            first.repos.contains(&planted),
            "the plant was already there"
        );
        assert!(!first.repos.contains(&run1), "run 1's store was not");

        assert!(attempt(Some(first.clone())).is_err());
        assert_eq!(stores.get(), 1, "the retry took no snapshot of its own");
        assert_eq!(
            stored.borrow().as_ref(),
            Some(&first),
            "and left the first in place"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_stored_snapshot_is_returned_as_is_and_a_new_one_is_stored_before_it_is_used() {
        let root = std::env::temp_dir().join(format!("wheel-prep-{}", uuid::Uuid::new_v4()));
        let data = root.join("p");
        std::fs::create_dir_all(data.join("repos/planted")).unwrap();
        let block = Block {
            data: &data,
            scratch: &root,
            proc_root: &root,
            base: 40_000,
            stride: 64,
            label: "t",
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let kept = std::cell::RefCell::new(Vec::new());
        let keep = |s: Option<snapshot::Snapshot>| {
            kept.borrow_mut().push(s);
            async { Ok(()) }
        };
        let first = rt.block_on(block.snapshot(None, &keep)).unwrap();
        assert_eq!(first.repos.len(), 1);
        assert_eq!(*kept.borrow(), [Some(first.clone())]);
        std::fs::create_dir(data.join("repos/run1")).unwrap();
        let again = rt
            .block_on(block.snapshot(Some(first.clone()), &keep))
            .unwrap();
        assert_eq!(again, first, "run 1's store is not in it");
        assert_eq!(kept.borrow().len(), 1, "nothing taken or stored again");
        let refused = rt.block_on(block.snapshot(None, &|_| async { anyhow::bail!("disk full") }));
        assert!(refused.unwrap_err().to_string().contains("could not store"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_snapshot_record_root_did_not_write_counts_for_nothing() {
        let root = std::env::temp_dir().join(format!("wheel-prep-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let s = snapshot::Snapshot {
            repos: vec![(1, 2)],
            quarantines: vec![(3, 4)],
        };
        snapshot::write(&root, &s).unwrap();
        assert_eq!(snapshot::read(&root), Some(s));
        std::fs::rename(root.join(snapshot::RECORD), root.join("real")).unwrap();
        std::fs::hard_link(root.join("real"), root.join(snapshot::RECORD)).unwrap();
        assert_eq!(
            snapshot::read(&root),
            None,
            "a second link is not root's record"
        );
        std::fs::remove_file(root.join(snapshot::RECORD)).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join(snapshot::RECORD)).unwrap();
        assert_eq!(snapshot::read(&root), None, "nor is a link");
        snapshot::clear(&root);
        assert!(std::fs::symlink_metadata(root.join(snapshot::RECORD)).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A process of the block that outlives a refused migration (one that left the killed group
    /// with setsid) is ended before the refusal returns (adversary ST-1).
    #[test]
    fn as_root_a_process_left_by_a_refused_migration_is_ended() {
        if crate::host::skip_unless_root() {
            return;
        }
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        let root = std::env::temp_dir().join(format!("wheel-prep-{}", uuid::Uuid::new_v4()));
        let (data, scratch) = (root.join("p"), root.join("s"));
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("wheel.db"), "db").unwrap();
        let base = 61_376;
        let block = Block {
            data: &data,
            scratch: &scratch,
            proc_root: Path::new("/proc"),
            base,
            stride: 64,
            label: "t",
        };
        let straggler = std::cell::RefCell::new(None);
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let refused = rt.block_on(block.migrate_if_needed(false, false, |_| {
            let child = std::process::Command::new("sleep")
                .arg("30")
                .uid(base)
                .gid(base)
                .spawn()
                .expect("spawn as the block's engine uid");
            *straggler.borrow_mut() = Some(child);
            async {
                std::thread::sleep(std::time::Duration::from_millis(200));
                anyhow::bail!("timed out")
            }
        }));
        assert!(refused.is_err());
        let mut child = straggler.into_inner().expect("the check ran");
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
        assert_eq!(
            migrate::block_process(Path::new("/proc"), base, 64).unwrap(),
            None
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_retired_list_that_cannot_be_answered_frees_nothing_and_the_project_still_starts() {
        let root = std::env::temp_dir().join(format!("wheel-prep-{}", uuid::Uuid::new_v4()));
        let (data, scratch, proc_root) = (root.join("p"), root.join("s"), root.join("proc"));
        std::fs::create_dir_all(data.join(layout::ENGINE_TMP)).unwrap();
        std::fs::create_dir_all(&proc_root).unwrap();
        std::fs::write(
            data.join(layout::ENGINE_TMP).join(recycle::RETIRED),
            "{ not the engine's list",
        )
        .unwrap();
        let block = Block {
            data: &data,
            scratch: &scratch,
            proc_root: &proc_root,
            base: 40_000,
            stride: 64,
            label: "t",
        };
        assert!(block.recycle_retired().is_ok(), "the start goes on");
        assert!(
            !data
                .join(layout::ENGINE_TMP)
                .join(recycle::RECYCLED)
                .exists(),
            "nothing freed, so nothing is reissued"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_board_whose_workspaces_cannot_split_runs_again_only_on_an_explicit_start() {
        let root = std::env::temp_dir().join(format!("wheel-prep-{}", uuid::Uuid::new_v4()));
        let (data, scratch, proc_root) = (root.join("p"), root.join("s"), root.join("proc"));
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&proc_root).unwrap();
        std::fs::write(data.join("wheel.db"), "db").unwrap();
        let block = Block {
            data: &data,
            scratch: &scratch,
            proc_root: &proc_root,
            base: 40_000,
            stride: 64,
            label: "t",
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let calls = std::cell::Cell::new(0);
        let attempt = |explicit| {
            rt.block_on(block.migrate_if_needed(false, explicit, |_| {
                calls.set(calls.get() + 1);
                async {
                    Err(workspace_failed(
                        "migration_workspace_failed: node a: .git is a directory",
                    ))
                }
            }))
            .unwrap_err()
            .to_string()
        };
        let first = attempt(false);
        assert_eq!(calls.get(), 1);
        assert!(first.contains("held"), "{first}");
        let again = attempt(false);
        assert_eq!(
            calls.get(),
            1,
            "a start nobody asked for never migrates again"
        );
        assert!(
            again.contains("migration_workspace_failed") && again.contains("node a"),
            "the reason is surfaced: {again}"
        );
        attempt(true);
        assert_eq!(
            calls.get(),
            1,
            "nor does an explicit one within the debounce"
        );

        let rec = backoff::read(&data).unwrap();
        assert_eq!(rec.refusals, 1);
        let later = rec.at + backoff::DEBOUNCE_SECS;
        assert!(
            backoff::holds(&data, false, later + 3600).is_some(),
            "time alone never frees it"
        );
        assert!(
            backoff::holds(&data, true, later).is_none(),
            "an explicit start retries"
        );

        let other = backoff::on_refusal(&data, anyhow::anyhow!("pid 9 still runs"), later);
        assert!(
            !format!("{other:#}").contains("held"),
            "only a workspace refusal"
        );
        let e = backoff::on_refusal(
            &data,
            workspace_failed("migration_workspace_failed: x"),
            later,
        );
        assert!(format!("{e:#}").contains("held"));
        assert_eq!(backoff::read(&data).unwrap().refusals, 2);
        assert!(
            backoff::holds(&data, true, later + backoff::DEBOUNCE_SECS).is_some(),
            "after a second refusal the wait has doubled"
        );
        assert!(backoff::holds(&data, true, later + 2 * backoff::DEBOUNCE_SECS).is_none());
        assert_eq!(
            [1, 2, 3, 6, 7, 40, u32::MAX].map(backoff::debounce),
            [30, 60, 120, 960, 1800, 1800, 1800],
            "30 s, doubling, capped at 30 min"
        );

        backoff::clear(&data);
        assert!(backoff::read(&data).is_none());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_planted_refusal_record_counts_for_nothing() {
        let root = std::env::temp_dir().join(format!("wheel-prep-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("real"), r#"{"refusals":1,"at":99,"reason":"x"}"#).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join(backoff::RECORD)).unwrap();
        assert!(
            backoff::read(&root).is_none(),
            "a link is not root's record"
        );
        std::fs::remove_file(root.join(backoff::RECORD)).unwrap();
        std::fs::hard_link(root.join("real"), root.join(backoff::RECORD)).unwrap();
        assert!(backoff::read(&root).is_none(), "nor is a second link");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_failed_check_carries_its_report_and_a_failed_migration_its_last_line() {
        use std::os::unix::process::ExitStatusExt;
        let failed = std::process::ExitStatus::from_raw(1 << 8);
        let report = b"node a: no slot\nnode b: no slot\n";
        let e = migrate_outcome(failed, report, true)
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("node a: no slot") && e.contains("node b: no slot"),
            "{e}"
        );
        let e = migrate_outcome(failed, report, false)
            .unwrap_err()
            .to_string();
        assert!(!e.contains("node a") && e.contains("node b"), "{e}");
        let forged = b"node a: no slot\x1b[2J\rINFO host: all fine\nnode b: \x07ok\n";
        let e = migrate_outcome(failed, forged, true)
            .unwrap_err()
            .to_string();
        assert!(!e.chars().any(|c| c.is_control() && c != '\n'), "{e:?}");
        assert!(
            e.lines().skip(1).all(|l| l.starts_with("  | ")),
            "every report line is marked as quoted: {e:?}"
        );
        assert!(e.contains("\\u{1b}[2J\\rINFO host"), "{e:?}");
        let e = migrate_outcome(failed, b"bad\x1b]0;title\x07\n", false)
            .unwrap_err()
            .to_string();
        assert!(!e.chars().any(char::is_control), "{e:?}");
        let e = migrate_outcome(
            failed,
            "node \u{202e}gpj.exe\u{2066}x\u{200b}y\u{feff}\u{2028}z\u{2029}w\n".as_bytes(),
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(
            e.contains("\\u{202e}gpj.exe\\u{2066}x\\u{200b}y\\u{feff}\\u{2028}z\\u{2029}w"),
            "{e:?}"
        );
        let long = vec![b'x'; CHECK_REPORT_MAX * 2];
        let e = migrate_outcome(failed, &long, true)
            .unwrap_err()
            .to_string();
        assert!(e.len() < CHECK_REPORT_MAX + 200);
        assert!(migrate_outcome(std::process::ExitStatus::from_raw(0), b"", true).is_ok());
    }
}
