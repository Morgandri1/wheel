// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! `--migrate-uids`: the engine's half of moving a project onto per-node uids
//! (docs/plans/engine-uid-split.md, mechanism 11).
//!
//! The engine only says who should own what. The host's root step does the
//! changing, and treats the manifest as input an agent may have steered: the
//! database it comes from was agent-writable before the split.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;
use wheel_board::NodeType;
use wheel_kernel::db::{self, board, slots};
use wheel_kernel::spawn::UidBlock;

pub const MANIFEST: &str = "uid-manifest.json";

/// The parents that hold one directory per node, named by its id.
const PER_NODE: [&str; 5] = ["creds", "run", "oauth-staging", "tmp", "repos"];

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Entry {
    /// Relative to the data directory.
    pub path: String,
    pub uid: u32,
}

#[derive(Debug, Serialize)]
struct Manifest {
    version: u32,
    base: u32,
    entries: Vec<Entry>,
}

/// A real directory, not a link to one.
fn is_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

/// Gives every node that runs children a slot, ends every node token, and
/// writes the manifest. Safe to repeat: a node keeps the slot it has.
pub fn migrate_uids(data_dir: &Path, block: UidBlock) -> Result<Vec<Entry>> {
    let conn = db::open(&data_dir.join("wheel.db"))?;
    let mut entries = Vec::new();
    let mut nodes = board::list(&conn)?;
    // So a board that does not fit is refused at the same node every time.
    nodes.sort_by_key(|node| node.id);
    for node in nodes {
        if !matches!(node.node_type(), NodeType::Agent | NodeType::Script) {
            continue;
        }
        let slot = slots::slot_for(&conn, node.id, block.slots())
            .with_context(|| format!("giving {} a uid", node.name))?;
        let uid = block.base() + 2 + slot;
        let id = node.id.to_string();
        let per_node = PER_NODE.iter().map(|parent| format!("{parent}/{id}"));
        let workspace = (node.node_type() == NodeType::Agent).then(|| format!("ws/{}", node.name));
        entries.extend(
            per_node
                .chain(workspace)
                .filter(|path| is_dir(&data_dir.join(path)))
                .map(|path| Entry { path, uid }),
        );
    }
    // Before the split any agent could read another's token.
    conn.execute("DELETE FROM node_tokens", [])?;
    // The host checks the database file itself; leave nothing beside it.
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    let manifest = Manifest {
        version: 1,
        base: block.base(),
        entries,
    };
    write_private(&data_dir.join(MANIFEST), &serde_json::to_vec(&manifest)?)?;
    Ok(manifest.entries)
}

/// A new file of the engine's own, renamed into place: whatever was at `path`
/// is replaced, never written through.
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let temp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)
        .with_context(|| format!("creating {}", temp.display()))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&temp, path).with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
#[path = "migrate_tests.rs"]
mod tests;
