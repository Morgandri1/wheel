// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! `--migrate-uids`: the engine's half of moving a project onto per-node uids
//! (docs/plans/engine-uid-split.md, mechanism 11).
//!
//! The engine only says who should own what. The host's root step does the
//! changing, and treats the manifest as input an agent may have steered: the
//! database it comes from was agent-writable before the split.
//!
//! The host reports the first prefixed line on stderr as the engine's refusal, so during
//! `--migrate-uids` and `--check` nothing else may write there before that line. Every child has
//! stdout and stderr piped or null, never inherited, and tracing and notes go to stdout.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use uuid::Uuid;
use wheel_board::{Node, NodeConfig, NodeType};
use wheel_kernel::db::{self, board, slots};
use wheel_kernel::layout::{self, Owner};
use wheel_kernel::spawn::{SystemUid, UidBlock};
use wheel_std_extensions::supervisor::scratch_key;

use crate::migrate_repos;
use crate::split::DATABASE_FILES;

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
    /// Shares are deferred: always empty, and written so.
    shared_workspaces: [(); 0],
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
    check_judged(data_dir, block, &database_names(data_dir)?)
}

fn check_judged(data_dir: &Path, block: UidBlock, database: &Database) -> Result<()> {
    let nodes = board_of(data_dir, database)?;
    distinct_scratch_keys(&nodes)?;
    enough_slots(data_dir, database, &nodes, block)?;
    migrate_repos::check(data_dir, &agents(&nodes))
}

/// Every node that runs children needs a uid, and deleted nodes' retired ones are not free yet.
fn enough_slots(
    data_dir: &Path,
    database: &Database,
    nodes: &[Node],
    block: UidBlock,
) -> Result<()> {
    let conn = read_only(data_dir, database)?;
    // A board from before the split has no table of them.
    let taken = slots::all(&conn).unwrap_or_default();
    let without = nodes
        .iter()
        .filter(|n| matches!(n.node_type(), NodeType::Agent | NodeType::Script))
        .filter(|n| !taken.iter().any(|s| !s.retired && s.node == n.id))
        .count();
    let needed = taken.len() + without;
    anyhow::ensure!(
        needed <= block.slots() as usize,
        "uid_slots_exhausted: {needed} uids are needed and a project has {}",
        block.slots()
    );
    Ok(())
}

/// The database, read without writing to it. A log that does not fit it is not opened: the file
/// is read alone, which is what the migration will see once it has set the log aside.
fn read_only(data_dir: &Path, database: &Database) -> Result<Connection> {
    let path = data_dir.join("wheel.db");
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    if database.unfit.is_none() {
        return Ok(Connection::open_with_flags(path, flags)?);
    }
    let path = path.to_str().context("a utf-8 data dir")?;
    // What a URI would take for its own syntax.
    let path = path
        .replace('%', "%25")
        .replace('?', "%3f")
        .replace('#', "%23");
    Ok(Connection::open_with_flags(
        format!("file:{path}?immutable=1"),
        flags | OpenFlags::SQLITE_OPEN_URI,
    )?)
}

/// The board, read without writing to it.
fn board_of(data_dir: &Path, database: &Database) -> Result<Vec<Node>> {
    board::list(&read_only(data_dir, database)?)
}

/// What the migration will not refuse and an operator should still know, for `--check` and the
/// run itself. Read before the run, which leaves repointed worktrees unrecognisable.
pub fn migration_notes(data_dir: &Path) -> Result<Vec<String>> {
    let data_dir = &std::fs::canonicalize(data_dir)?;
    let database = database_names(data_dir)?;
    let nodes = board_of(data_dir, &database)?;
    let mut notes = migrate_repos::unfinished(data_dir, &agents(&nodes))?;
    notes.extend(anonymous_workspaces(&nodes));
    if database.unfit.is_some() {
        notes.push(
            "WARNING: database_log_set_aside: wheel.db-wal does not fit wheel.db; it is not \
             opened, the migration renames it aside, and what only it held is lost"
                .into(),
        );
    }
    Ok(notes)
}

/// After the split a mirror is fetched with a workspace's `vault_ref` or with nothing.
fn anonymous_workspaces(nodes: &[Node]) -> impl Iterator<Item = String> + '_ {
    nodes
        .iter()
        .filter_map(|node| Some((&node.name, node.config.as_agent()?)))
        .flat_map(|(name, agent)| {
            agent
                .workspaces
                .iter()
                .filter(|ws| ws.git.as_ref().is_some_and(|git| git.vault_ref.is_none()))
                .map(move |ws| {
                    format!("INFO: {name}: workspace {} is fetched anonymously", ws.path)
                })
        })
}

/// Gives every node that runs children a slot, ends every node token, and
/// writes the manifest into `engine-tmp/`, which the host has made. Safe to repeat: a node keeps
/// the slot it has.
pub fn migrate_uids(data_dir: &Path, block: UidBlock) -> Result<Vec<NodeEntry>> {
    migrate_uids_seeing(data_dir, block, Path::new("/proc"))
}

fn migrate_uids_seeing(
    data_dir: &Path,
    block: UidBlock,
    proc_root: &Path,
) -> Result<Vec<NodeEntry>> {
    // Everything moved below was written by agents, so none may still be writing.
    quiet(proc_root, block)?;
    // Git records real paths, and the workspaces' pointers are matched against them.
    let data_dir = &std::fs::canonicalize(data_dir)?;
    let mut database = database_names(data_dir)?;
    set_aside_unfit_wal(data_dir, &mut database)?;
    // Everything that can refuse is asked first, so a refused board is left as it was.
    check_judged(data_dir, block, &database)?;
    // Before anything writes to it.
    unlink_database_copies(data_dir, database.names)?;
    let conn = db::open(&data_dir.join("wheel.db"))?;
    let mut entries = Vec::new();
    let mut nodes = board::list(&conn)?;
    // So a board that does not fit is refused at the same node every time.
    nodes.sort_by_key(|node| node.id);
    distinct_scratch_keys(&nodes)?;
    // Before the listing below, so each node's new store is in the manifest.
    let stored = migrate_repos::privatise(data_dir, &agents(&nodes))?;
    for node in nodes {
        if !matches!(node.node_type(), NodeType::Agent | NodeType::Script) {
            continue;
        }
        let slot = slots::slot_for(&conn, node.id, block.slots())
            .with_context(|| format!("giving {} a uid", node.name))?;
        let uid = block.base() + 2 + slot;
        let id = node.id.to_string();
        let per_node = PER_NODE
            .iter()
            // A store this run did not make could have been planted: the host quarantines it.
            .filter(|parent| **parent != "repos" || stored.contains(&node.id))
            .map(|parent| format!("{parent}/{id}"));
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
    let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
    anyhow::ensure!(
        busy == 0,
        "wheel.db is still in use, so its log could not be emptied"
    );
    let manifest = Manifest {
        version: 1,
        base: block.base(),
        nodes: entries,
        shared_workspaces: [],
    };
    write_private(
        &data_dir.join(layout::ENGINE_TMP.name).join(MANIFEST),
        &serde_json::to_vec(&manifest)?,
    )?;
    Ok(manifest.nodes)
}

/// No process but this one may hold any uid or the group of the block's.
fn quiet(proc_root: &Path, block: UidBlock) -> Result<()> {
    let last = Owner::System(SystemUid::Builder).ids(block).0;
    let ours = block.base()..=last;
    let listed = || format!("uid_block_unknown: cannot list {}", proc_root.display());
    for entry in std::fs::read_dir(proc_root).with_context(listed)? {
        let entry = entry.with_context(listed)?;
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid == std::process::id() {
            continue;
        }
        let status = match std::fs::read_to_string(entry.path().join("status")) {
            Ok(status) => status,
            // Exited since it was listed.
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    || e.raw_os_error() == Some(libc::ESRCH) =>
            {
                continue
            }
            Err(e) => anyhow::bail!("uid_block_unknown: pid {pid}: {e}"),
        };
        let field = |name| {
            status
                .lines()
                .find_map(|line: &str| line.strip_prefix(name))
        };
        if field("State:").is_some_and(|state| state.trim_start().starts_with('Z')) {
            continue;
        }
        let held = field("Uid:").is_some_and(|ids| {
            ids.split_whitespace()
                .filter_map(|id| id.parse().ok())
                .any(|id| ours.contains(&id))
        });
        anyhow::ensure!(
            !held,
            "uid_block_busy: pid {pid} is still running under this project's uids"
        );
    }
    Ok(())
}

/// The page sizes a log and its database state, where their headers are long enough to say.
struct UnfitWal {
    log_page: Option<u32>,
    db_page: Option<u32>,
}

/// Why SQLite may not be shown the log beside the database: a log of another page size makes it
/// read memory it never filled (RUSTSEC-2026-0459). No log, or an empty one, fits.
fn unfit_wal(data_dir: &Path) -> Result<Option<UnfitWal>> {
    let header = |name: &str, len: usize| -> Result<Option<Vec<u8>>> {
        let mut read = Vec::new();
        match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(data_dir.join(name))
        {
            Ok(file) => file.take(len as u64).read_to_end(&mut read)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("opening {name}")),
        };
        Ok(Some(read))
    };
    let Some(wal) = header("wheel.db-wal", 32)?.filter(|wal| !wal.is_empty()) else {
        return Ok(None);
    };
    let db_page = header("wheel.db", 100)?
        .filter(|db| db.len() == 100)
        .map(|db| match u16::from_be_bytes([db[16], db[17]]) {
            1 => 65536,
            size => u32::from(size),
        });
    let word = |at: usize| {
        wal.get(at..at + 4)
            .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    };
    let log_page = word(8);
    let fits = wal.len() == 32
        && matches!(word(0), Some(0x377f_0682 | 0x377f_0683))
        && db_page.is_some()
        && log_page == db_page;
    Ok((!fits).then_some(UnfitWal { log_page, db_page }))
}

/// Renamed, so that nothing opens it, with the index built over it.
fn set_aside_unfit_wal(data_dir: &Path, database: &mut Database) -> Result<()> {
    let Some(unfit) = database.unfit.take() else {
        return Ok(());
    };
    let suffix = Uuid::new_v4().simple().to_string();
    // The index first: a run that stops in between leaves the log to be judged again.
    for name in ["wheel.db-shm", "wheel.db-wal"] {
        let aside = data_dir.join(format!("{name}.set-aside-{suffix}"));
        match std::fs::rename(data_dir.join(name), &aside) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("setting {name} aside")),
        }
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&aside)
            .and_then(|file| file.set_permissions(std::fs::Permissions::from_mode(0o600)))
            .with_context(|| format!("closing {} to others", aside.display()))?;
        tracing::warn!(
            event = "database_log_set_aside",
            file = name,
            now = %aside.display(),
            log_page_size = ?unfit.log_page,
            database_page_size = ?unfit.db_page,
            "wheel.db-wal does not fit wheel.db; it was not opened, and what only it held is lost"
        );
    }
    Ok(())
}

fn effective_uid() -> u32 {
    // SAFETY: takes no arguments and cannot fail.
    unsafe { libc::geteuid() }
}

/// What the database files were found to be, once, before SQLite is shown any of them.
struct Database {
    /// The most names any of them has.
    names: u64,
    unfit: Option<UnfitWal>,
}

/// Refuses a database file that is not the engine's plain file, and judges the log.
fn database_names(data_dir: &Path) -> Result<Database> {
    let mut names = 1;
    for name in DATABASE_FILES {
        let found = match std::fs::symlink_metadata(data_dir.join(name)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            other => other.with_context(|| format!("inspecting {name}"))?,
        };
        anyhow::ensure!(
            found.is_file() && found.uid() == effective_uid(),
            "database_untrusted: {name} is not a regular file of the engine's own"
        );
        names = names.max(found.nlink());
    }
    Ok(Database {
        names,
        unfit: unfit_wal(data_dir)?,
    })
}

/// An agent could give `wheel.db` a second name before the split, and keep reading and writing
/// the board through it. SQLite writes a fresh file, which takes the database's name; the old
/// one is left to whoever holds the other name.
fn unlink_database_copies(data_dir: &Path, names: u64) -> Result<()> {
    let db = data_dir.join("wheel.db");
    let engine = effective_uid();
    if names == 1 {
        return Ok(());
    }
    let old = std::fs::symlink_metadata(&db).context("inspecting wheel.db")?;
    let fresh = data_dir.join(format!("wheel.db.migrate-{}", Uuid::new_v4().simple()));
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    Connection::open_with_flags(&db, flags)?
        .execute(
            "VACUUM INTO ?1",
            [fresh.to_str().context("a utf-8 data dir")?],
        )
        .context("copying wheel.db away from its other names")?;
    for sidecar in ["wheel.db-wal", "wheel.db-shm", "wheel.db-journal"] {
        match std::fs::remove_file(data_dir.join(sidecar)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("removing {sidecar}"))
            }
            _ => {}
        }
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&fresh)?;
    let made = file.metadata()?;
    anyhow::ensure!(
        made.is_file() && made.nlink() == 1 && made.uid() == engine,
        "the copy of wheel.db is not the engine's own file"
    );
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    let sound: String = Connection::open_with_flags(
        &fresh,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?
    .query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    anyhow::ensure!(sound == "ok", "the copy of wheel.db is damaged: {sound}");
    file.sync_all()?;
    let others = other_names(data_dir, &old);
    std::fs::rename(&fresh, &db).context("putting the fresh wheel.db in place")?;
    std::fs::File::open(data_dir)?.sync_all()?;
    tracing::warn!(
        event = "database_replaced",
        old_inode = old.ino(),
        links = names,
        other_paths = ?others,
        "wheel.db had another name; the board now lives in a fresh file"
    );
    Ok(())
}

/// Far more than a data dir holds; a tree planted to be endless stops the search, not the run.
const SEARCH_MAX: usize = 1_000_000;

/// Where else below `data_dir` the old database is linked, for the event that says it was
/// replaced. Links are not followed, and what cannot be listed is passed over.
fn other_names(data_dir: &Path, old: &std::fs::Metadata) -> Vec<std::path::PathBuf> {
    let db = data_dir.join("wheel.db");
    let mut found = Vec::new();
    let mut dirs = vec![data_dir.to_path_buf()];
    let mut seen = 0;
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            seen += 1;
            if seen > SEARCH_MAX {
                return found;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                dirs.push(entry.path());
            } else if (meta.dev(), meta.ino()) == (old.dev(), old.ino()) && entry.path() != db {
                found.push(entry.path());
            }
        }
    }
    found.sort();
    found
}

/// A new file of the engine's own, renamed into place: whatever was at `path`
/// is replaced, never written through. Both the file and the rename are on disk
/// on return.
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
    std::fs::rename(&temp, path).with_context(|| format!("writing {}", path.display()))?;
    let dir = path
        .parent()
        .with_context(|| format!("{} is in no directory", path.display()))?;
    std::fs::File::open(dir)
        .and_then(|dir| dir.sync_all())
        .with_context(|| format!("syncing {}", dir.display()))
}

#[cfg(test)]
#[path = "migrate_tests.rs"]
mod tests;
