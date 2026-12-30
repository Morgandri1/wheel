// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! `--migrate-uids`: the engine's half of moving a project onto per-node uids
//! (docs/plans/engine-uid-split.md, mechanism 11).
//!
//! The engine only says who should own what. The host's root step does the
//! changing, and treats the manifest as input an agent may have steered: the
//! database it comes from was agent-writable before the split.

use std::collections::HashMap;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use uuid::Uuid;
use wheel_board::{Node, NodeConfig, NodeType};
use wheel_kernel::db::{self, board, slots};
use wheel_kernel::layout;
use wheel_kernel::spawn::UidBlock;
use wheel_std_extensions::supervisor::scratch_key;

use crate::migrate_repos;

pub const MANIFEST: &str = "uid-manifest.json";

/// The parents that hold one directory per node, named by its id.
const PER_NODE: [&str; 5] = ["creds", "run", "oauth-staging", "tmp", "repos"];

// The host parses this strictly (`host::migrate`): a field added here and not there refuses the
// migration.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct NodeEntry {
    pub node: Uuid,
    /// The node's directory name under each per-node parent.
    pub key: String,
    /// The node's directory name under the project's scratch.
    pub scratch_key: String,
    pub uid: u32,
    /// `<parent>/<name>`, relative to the data directory.
    pub paths: Vec<String>,
}

#[derive(Debug, Serialize)]
struct Manifest {
    version: u32,
    base: u32,
    nodes: Vec<NodeEntry>,
    /// Uids of deleted nodes, not to be given out until the host has cleaned up after them.
    retired: Vec<u32>,
}

/// A real directory, not a link to one.
fn is_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

/// The agents whose git stores the migration moves.
fn agents(nodes: &[Node]) -> Vec<migrate_repos::Agent> {
    nodes
        .iter()
        .filter_map(|node| match &node.config {
            NodeConfig::Agent(agent) => Some(migrate_repos::Agent {
                node: node.id,
                name: node.name.to_string(),
                urls: agent
                    .workspaces
                    .iter()
                    .filter_map(|ws| ws.git.as_ref().map(|git| git.url.clone()))
                    .collect(),
            }),
            _ => None,
        })
        .collect()
}

/// Two nodes with one scratch directory would share it.
fn distinct_scratch_keys(nodes: &[Node]) -> Result<()> {
    let mut seen = HashMap::new();
    for node in nodes {
        if let Some(other) = seen.insert(scratch_key(node.id), &node.name) {
            anyhow::bail!(
                "scratch_key_collision: the ids of {other} and {} begin alike",
                node.name
            );
        }
    }
    Ok(())
}

/// `--migrate-uids --check`: everything the migration would refuse for, found without writing, so
/// a release can run it against a live project before stopping it.
pub fn check_uids(data_dir: &Path, block: UidBlock) -> Result<()> {
    let data_dir = &std::fs::canonicalize(data_dir)?;
    let conn = Connection::open_with_flags(
        data_dir.join("wheel.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let nodes = board::list(&conn)?;
    distinct_scratch_keys(&nodes)?;
    let needed = nodes
        .iter()
        .filter(|n| matches!(n.node_type(), NodeType::Agent | NodeType::Script))
        .count();
    anyhow::ensure!(
        needed <= block.slots() as usize,
        "uid_slots_exhausted: {needed} nodes run children and a project has {} uids",
        block.slots()
    );
    migrate_repos::check(data_dir, &agents(&nodes))
}

/// Gives every node that runs children a slot, ends every node token, and
/// writes the manifest into `engine-tmp/`, which the host has made. Safe to repeat: a node keeps
/// the slot it has.
pub fn migrate_uids(data_dir: &Path, block: UidBlock) -> Result<Vec<NodeEntry>> {
    // Git records real paths, and the workspaces' pointers are matched against them.
    let data_dir = &std::fs::canonicalize(data_dir)?;
    let conn = db::open(&data_dir.join("wheel.db"))?;
    let mut entries = Vec::new();
    let mut nodes = board::list(&conn)?;
    // So a board that does not fit is refused at the same node every time.
    nodes.sort_by_key(|node| node.id);
    distinct_scratch_keys(&nodes)?;
    // Before the listing below, so each node's new store is in the manifest.
    migrate_repos::privatise(data_dir, &agents(&nodes))?;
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
        let paths = per_node
            .chain(workspace)
            .filter(|path| is_dir(&data_dir.join(path)))
            .collect();
        entries.push(NodeEntry {
            node: node.id,
            key: id.clone(),
            scratch_key: scratch_key(node.id),
            uid,
            paths,
        });
    }
    // Before the split any agent could read another's token.
    conn.execute("DELETE FROM node_tokens", [])?;
    // The host checks the database file itself; leave nothing beside it.
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    let manifest = Manifest {
        version: 1,
        base: block.base(),
        nodes: entries,
        retired: slots::all(&conn)?
            .into_iter()
            .filter(|slot| slot.retired)
            .map(|slot| block.base() + 2 + slot.slot)
            .collect(),
    };
    write_private(
        &data_dir.join(layout::ENGINE_TMP.name).join(MANIFEST),
        &serde_json::to_vec(&manifest)?,
    )?;
    Ok(manifest.nodes)
}

/// A new file of the engine's own, renamed into place: whatever was at `path`
/// is replaced, never written through.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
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
