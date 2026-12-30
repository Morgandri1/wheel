// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! What the disk says about uids already given out.
//!
//! `host.db` holds the watermark, so losing or resetting it would reissue uids whose files are
//! still there. The owners of those files put a floor under it.

use anyhow::{Context, Result};
use std::ops::Range;
use std::path::{Path, PathBuf};

/// `nobody` and the two "no such uid" values. Things that are not ours run and own files as these.
pub(crate) fn is_reserved(uid: u32) -> bool {
    matches!(uid, 65_534 | 65_535 | u32::MAX) || probe_block().contains(&uid)
}

fn probe_block() -> std::ops::Range<u32> {
    let base = super::config::PROBE_BLOCK_BASE;
    base..base + super::config::UID_BLOCK
}

/// Whether the block at `base` would give a project `nobody`, its 16-bit "no such uid", or any
/// uid of the boot self-probe's block.
pub(crate) fn holds_reserved(base: u32, stride: u32) -> bool {
    let block = base..base.saturating_add(stride);
    [65_534, 65_535].iter().any(|uid| block.contains(uid))
        || (block.start < probe_block().end && probe_block().start < block.end)
}

/// The first base above every uid in `uids` that owns a top-level entry of any of `dirs`, or `None`
/// if none does. Links are not followed. A directory that is absent says nothing; one that cannot
/// be read is an error, since going on could hand out a uid that is taken.
#[cfg(unix)]
pub(crate) fn floor(dirs: &[PathBuf], uids: &Range<u32>, stride: u32) -> Result<Option<u32>> {
    let mut highest = None;
    for dir in dirs {
        highest = highest.max(highest_owner(dir, uids)?);
    }
    highest
        .map(|uid| {
            let blocks = (uid - uids.start) / stride + 1;
            blocks
                .checked_mul(stride)
                .and_then(|offset| uids.start.checked_add(offset))
                .map(|base| base.min(uids.end))
                .context("uid range exhausted")
        })
        .transpose()
}

#[cfg(not(unix))]
pub(crate) fn floor(_: &[PathBuf], _: &Range<u32>, _: u32) -> Result<Option<u32>> {
    Ok(None)
}

#[cfg(unix)]
fn highest_owner(dir: &Path, uids: &Range<u32>) -> Result<Option<u32>> {
    use std::os::unix::fs::MetadataExt;
    let listing = || format!("listing {}", dir.display());
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(listing),
    };
    let mut highest = None;
    for entry in entries {
        let entry = entry.with_context(listing)?;
        let owner = match entry.metadata() {
            Ok(meta) => meta.uid(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(e).with_context(|| format!("inspecting {}", entry.path().display()));
            }
        };
        if uids.contains(&owner) && !is_reserved(owner) {
            highest = highest.max(Some(owner));
        }
    }
    Ok(highest)
}

/// Remove the top-level entries of `scratch_root` owned by a project uid that no record holds.
/// Scratch is disposable, so this needs no certainty about whose it was. Links are removed, never
/// followed; a failure is logged and the sweep goes on.
#[cfg(unix)]
pub(crate) fn sweep_scratch(scratch_root: &Path, uids: &Range<u32>, bases: &[u32], stride: u32) {
    use std::os::unix::fs::MetadataExt;
    let entries = match std::fs::read_dir(scratch_root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            tracing::error!(dir = %scratch_root.display(), error = %e, "cannot sweep scratch");
            return;
        }
    };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let owner = meta.uid();
        let held = bases
            .iter()
            .any(|&base| owner >= base && owner - base < stride);
        if !uids.contains(&owner) || is_reserved(owner) || held {
            continue;
        }
        let path = entry.path();
        tracing::warn!(path = %path.display(), owner, "removing scratch no project holds");
        // As the stray uid itself, never root: one owner is known here (adversary M2).
        if let Err(e) = remove_as(&path, Some((owner, owner))) {
            if !unlink_emptied(&path) {
                tracing::error!(path = %path.display(), error = %e, "could not remove it");
            }
        }
    }
}

/// The stray uid can empty its tree but not unlink its top-level name, which needs write on
/// root's scratch root (adversary SW-1). What is left is unlinked by root, one entry only: an
/// emptied dir by rmdir, which removes nothing else, or a non-dir by unlink, which follows no
/// link. A dir that is not empty stays. Only root can change names in the scratch root, so the
/// name cannot be swapped between rm and this.
#[cfg(unix)]
fn unlink_emptied(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        Ok(meta) if meta.is_dir() => std::fs::remove_dir(path).is_ok(),
        Ok(_) => std::fs::remove_file(path).is_ok(),
    }
}

/// Remove whatever is at `path` as `owner` (when the host is root), without following it if it
/// is a link. Nothing there is fine. On Linux by `rm` in a child
/// ([`crate::host::migrate::rm_at`], adversary M2): no tree, however deep, is walked by the host.
/// Root's own deletes, with no one owner, go through [`crate::host::migrate::remove_held`].
#[cfg(target_os = "linux")]
pub(crate) fn remove_as(path: &Path, owner: Option<(u32, u32)>) -> std::io::Result<()> {
    use std::os::fd::AsFd;
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(std::io::Error::other(format!(
            "{} has no parent",
            path.display()
        )));
    };
    let parent = match crate::host::migrate::open_dir(parent) {
        Ok(fd) => fd,
        Err(e) if is_missing(&e) => return Ok(()),
        Err(e) => return Err(std::io::Error::other(format!("{e:#}"))),
    };
    let name = std::ffi::CString::new(name.as_encoded_bytes())
        .map_err(|_| std::io::Error::other("a nul in the name"))?;
    crate::host::migrate::rm_at(parent.as_fd(), &name, owner)
        .map_err(|e| std::io::Error::other(format!("{e:#}")))
}

#[cfg(target_os = "linux")]
fn is_missing(e: &anyhow::Error) -> bool {
    e.downcast_ref::<std::io::Error>()
        .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn remove_as(path: &Path, _owner: Option<(u32, u32)>) -> std::io::Result<()> {
    remove(path)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn remove(path: &Path) -> std::io::Result<()> {
    let gone = std::fs::symlink_metadata(path).and_then(|meta| {
        if meta.is_dir() {
            std::fs::remove_dir_all(path)
        } else {
            std::fs::remove_file(path)
        }
    });
    match gone {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn the_probe_block_is_never_a_projects() {
        let probe = crate::host::config::PROBE_BLOCK_BASE;
        assert!(holds_reserved(probe, 64));
        assert!(
            holds_reserved(probe - 32, 64),
            "a block overlapping it from below"
        );
        assert!(holds_reserved(probe + 63, 64));
        assert!(
            !holds_reserved(probe - 64, 64),
            "the block just under it is free"
        );
        assert!(is_reserved(probe) && is_reserved(probe + 63));
        assert!(!is_reserved(probe - 1) && !is_reserved(probe + 64));
    }

    #[test]
    fn the_sweep_removes_only_what_no_record_holds_and_follows_no_link() {
        use std::os::unix::fs::MetadataExt;
        let dir = std::env::temp_dir().join(format!("wheel-sweep-{}", uuid::Uuid::new_v4()));
        let (scratch, outside) = (dir.join("scratch"), dir.join("outside"));
        std::fs::create_dir_all(scratch.join("left")).unwrap();
        std::fs::write(scratch.join("left/f"), "").unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("kept"), "").unwrap();
        std::os::unix::fs::symlink(&outside, scratch.join("link")).unwrap();
        // SAFETY: geteuid takes no arguments and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            std::os::unix::fs::chown(scratch.join("left"), Some(30_000), None).unwrap();
            std::os::unix::fs::chown(scratch.join("left/f"), Some(30_000), None).unwrap();
            std::os::unix::fs::lchown(scratch.join("link"), Some(30_000), None).unwrap();
        }
        let owner = std::fs::metadata(scratch.join("left")).unwrap().uid();

        sweep_scratch(&scratch, &(1..u32::MAX), &[owner], 64);
        assert!(
            scratch.join("left").exists(),
            "a held directory was removed"
        );

        sweep_scratch(&scratch, &(1..owner), &[], 64);
        assert!(
            scratch.join("left").exists(),
            "a directory owned past the range was removed"
        );

        // Under root, rm as 30_000 empties "left" but cannot unlink it from root's dir: root
        // finishes it (adversary SW-1).
        sweep_scratch(&scratch, &(1..u32::MAX), &[], 64);
        assert_eq!(std::fs::read_dir(&scratch).unwrap().count(), 0);
        assert!(outside.join("kept").exists(), "the link was followed");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_owner_at_or_past_the_end_of_the_range_does_not_move_the_floor() {
        use std::os::unix::fs::MetadataExt;
        let dir = std::env::temp_dir().join(format!("wheel-floor-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let left = dir.join("left");
        std::fs::write(&left, "").unwrap();
        // SAFETY: geteuid takes no arguments and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            std::os::unix::fs::chown(&left, Some(30_000), None).unwrap();
        }
        let owner = std::fs::metadata(&left).unwrap().uid();
        let dirs = [dir.clone()];

        assert_eq!(floor(&dirs, &(1..owner), 64).unwrap(), None);
        // Inside the range it counts, and the floor stops at the end.
        assert_eq!(floor(&dirs, &(1..owner + 1), 64).unwrap(), Some(owner + 1));
        std::fs::remove_dir_all(&dir).ok();
    }
}
