// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! What the disk says about uids already given out (finding 069).
//!
//! `host.db` holds the watermark, so losing or resetting it would reissue uids whose files are
//! still there. The owners of those files put a floor under it.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// `nobody` and the two "no such uid" values. Things that are not ours run and own files as these.
pub(crate) fn is_reserved(uid: u32) -> bool {
    matches!(uid, 65_534 | 65_535 | u32::MAX)
}

/// The first base above every project uid that owns a top-level entry of any of `dirs`, or `None`
/// if none does. Links are not followed. A directory that is absent says nothing; one that cannot
/// be read is an error, since going on could hand out a uid that is taken.
#[cfg(unix)]
pub(crate) fn floor(dirs: &[PathBuf], range_start: u32, stride: u32) -> Result<Option<u32>> {
    let mut highest = None;
    for dir in dirs {
        highest = highest.max(highest_owner(dir, range_start)?);
    }
    highest
        .map(|uid| {
            let blocks = (uid - range_start) / stride + 1;
            blocks
                .checked_mul(stride)
                .and_then(|offset| range_start.checked_add(offset))
                .context("uid range exhausted")
        })
        .transpose()
}

#[cfg(not(unix))]
pub(crate) fn floor(_: &[PathBuf], _: u32, _: u32) -> Result<Option<u32>> {
    Ok(None)
}

#[cfg(unix)]
fn highest_owner(dir: &Path, range_start: u32) -> Result<Option<u32>> {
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
        if owner >= range_start && !is_reserved(owner) {
            highest = highest.max(Some(owner));
        }
    }
    Ok(highest)
}
