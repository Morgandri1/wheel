// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! What root does to a project's data dir before its engine runs, the same for both backends
//! (finding 070 H5/H6): the one-time uid split migration, the layout, and freeing retired slots.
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

    /// Brings a dir from before the uid split to its layout, once (plan Mechanism 11). The engine
    /// says which node owns what (`run_migrate_uids` runs `wheel-engine --migrate-uids` as the
    /// block's engine); root checks that answer, and the tree, while nothing of the block is
    /// alive. A dir that never had a database has no owners to find. A missing or marked dir is
    /// left alone. `run_migrate_uids(true)` is the engine's read-only `--check`, run first, before
    /// anything is stopped or changed: a board the split cannot place refuses here, whole.
    /// `recorded` is root's own record that the dir was migrated (host.db); the in-dir marker
    /// only counts when it is root's single-link file.
    pub async fn migrate_if_needed<F, Fut>(&self, recorded: bool, run_migrate_uids: F) -> Result<()>
    where
        F: Fn(bool) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let data = self.data;
        if recorded || std::fs::symlink_metadata(data).is_err() || migrate::is_marked(data) {
            return Ok(());
        }
        let needed = migrate::space_needed(data)?;
        let free = crate::host::disk::space(data)?.free_bytes;
        if free < needed {
            bail!("refusing to start: migration_disk_low: the uid split migration needs {needed} bytes free on the data volume and {free} are");
        }
        let has_db = std::fs::symlink_metadata(data.join("wheel.db")).is_ok();
        if has_db {
            run_migrate_uids(true).await?;
        }
        self.ensure_quiet()?;
        if has_db {
            layout::ensure_dir(&self.engine_tmp(), self.base, self.base, 0o700)?;
            run_migrate_uids(false).await?;
            self.ensure_quiet()?;
        }
        let mut owner = migrate::Kernel;
        let mut mig = migrate::Migration::new(data, self.ids(), &mut owner)?;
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
        // The old scratch was one uid's; it is quarantined whole, and the layout step makes the
        // split one.
        if let Some(aside) = quarantine_old_scratch(self.scratch)? {
            tracing::warn!(project = %self.label, quarantine = %aside.display(), "quarantined the old scratch");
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
        if !migrate::is_marked(self.data) {
            let fd = migrate::open_dir(self.data)?;
            migrate::write_marker(std::os::fd::AsFd::as_fd(&fd), &mut migrate::Kernel)?;
        }
        layout::ensure_scratch(self.scratch, ids)
    }

    /// Frees the slots of deleted nodes once nothing of theirs is left (H6). Runs after the layout
    /// is in place and before the engine, which reads the freed list at boot.
    pub fn recycle_retired(&self) -> Result<()> {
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
        let freed = freed.context("refusing to start: recycling retired slots failed")?;
        tracing::info!(project = %self.label, ?freed, "recycled retired slots");
        Ok(())
    }
}

/// How much of a failed `--migrate-uids --check` report goes into the refusal.
const CHECK_REPORT_MAX: usize = 4096;

/// A `--migrate-uids` run's exit as the start's outcome. A failed `--check` carries its whole
/// report (capped); a failed migration its last line.
pub(crate) fn migrate_outcome(
    status: std::process::ExitStatus,
    stderr: &[u8],
    check: bool,
) -> Result<()> {
    if status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(stderr);
    if check {
        let report: String = stderr.chars().take(CHECK_REPORT_MAX).collect();
        bail!("refusing to start: the uid split cannot place this board (wheel-engine --migrate-uids --check exited with {status}):\n{}", report.trim_end());
    }
    bail!(
        "refusing to start: wheel-engine --migrate-uids exited with {status}: {}",
        stderr.lines().last().unwrap_or("")
    )
}

/// `S` as one uid left it before the split, moved aside under the scratch root (plan Q2), never
/// walked. Absent is fine.
fn quarantine_old_scratch(scratch: &Path) -> Result<Option<std::path::PathBuf>> {
    let (Some(parent), Some(name)) = (scratch.parent(), scratch.file_name()) else {
        anyhow::bail!("{} has no parent", scratch.display());
    };
    if std::fs::symlink_metadata(scratch).is_err() {
        return Ok(None);
    }
    let parent_fd = migrate::open_dir(parent)?;
    let name = migrate::cstr(name.to_str().context("the scratch dir is not utf-8")?)?;
    // SAFETY: no arguments, cannot fail. Root in production; the caller in a test.
    let me = unsafe { libc::geteuid() };
    let aside = migrate::move_aside(parent_fd.as_fd(), &name, &mut migrate::Kernel, me)?;
    Ok(Some(parent.join(aside)))
}

#[cfg(test)]
mod quarantine_tests {
    use super::*;

    #[test]
    fn the_old_scratch_is_moved_aside_whole_and_never_walked() {
        let root = std::env::temp_dir().join(format!("wheel-prep-{}", uuid::Uuid::new_v4()));
        let s = root.join("20000");
        std::fs::create_dir_all(s.join("deep")).unwrap();
        std::os::unix::fs::symlink("/etc", s.join("deep/planted")).unwrap();
        let aside = quarantine_old_scratch(&s).unwrap().unwrap();
        assert!(!s.exists());
        assert!(std::fs::symlink_metadata(aside.join("deep/planted"))
            .unwrap()
            .file_type()
            .is_symlink());
        use std::os::unix::fs::MetadataExt;
        assert_eq!(std::fs::metadata(&aside).unwrap().mode() & 0o7777, 0o700);
        assert_eq!(quarantine_old_scratch(&s).unwrap(), None, "absent is fine");
        std::fs::remove_dir_all(&root).unwrap();
    }
    #[test]
    fn the_read_only_check_runs_first_and_a_refusal_stops_everything() {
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
            .block_on(block.migrate_if_needed(true, |_| async {
                anyhow::bail!("a recorded split never migrates again")
            }))
            .is_ok());
        let refused = rt.block_on(block.migrate_if_needed(false, |check| {
            calls.borrow_mut().push(check);
            async { anyhow::bail!("node x does not fit") }
        }));
        assert!(refused.is_err());
        assert_eq!(*calls.borrow(), [true], "only the check ran");
        assert!(
            !data.join(layout::ENGINE_TMP).exists(),
            "nothing was changed"
        );

        calls.borrow_mut().clear();
        let busy = rt.block_on(block.migrate_if_needed(false, |check| {
            calls.borrow_mut().push(check);
            async { Ok(()) }
        }));
        assert!(busy.unwrap_err().to_string().contains("pid 9"));
        assert_eq!(
            *calls.borrow(),
            [true],
            "checked before the block is found busy"
        );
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
        let long = vec![b'x'; CHECK_REPORT_MAX * 2];
        let e = migrate_outcome(failed, &long, true)
            .unwrap_err()
            .to_string();
        assert!(e.len() < CHECK_REPORT_MAX + 200);
        assert!(migrate_outcome(std::process::ExitStatus::from_raw(0), b"", true).is_ok());
    }
}
