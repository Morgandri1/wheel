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
    /// left alone.
    pub async fn migrate_if_needed<F, Fut>(&self, run_migrate_uids: F) -> Result<()>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let data = self.data;
        if std::fs::symlink_metadata(data).is_err() || migrate::is_marked(data) {
            return Ok(());
        }
        let needed = migrate::space_needed(data)?;
        let free = crate::host::disk::space(data)?.free_bytes;
        if free < needed {
            bail!("refusing to start: migration_disk_low: the uid split migration needs {needed} bytes free on the data volume and {free} are");
        }
        self.ensure_quiet()?;
        let has_db = std::fs::symlink_metadata(data.join("wheel.db")).is_ok();
        if has_db {
            layout::ensure_dir(&self.engine_tmp(), self.base, self.base, 0o700)?;
            run_migrate_uids().await?;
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
}
