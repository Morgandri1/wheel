// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Rollback floors: state an older binary would get wrong, so that while any of
//! it exists only a binary that knows about it may be put back. The newer binary
//! is the one rolling back, so it does the refusing. Each floor is one entry in
//! [`FLOORS`]; the override, failing closed and the record are shared.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags};
use sha2::{Digest, Sha256};
use wheel_kernel::db::board;

/// How long an override stays good.
pub const OVERRIDE_TTL_SECS: u64 = 60 * 60;

/// One floor.
#[derive(Clone, Copy)]
pub struct Floor {
    /// What `wheeld --features` prints for a build at or above the floor. A build
    /// without it, or from before the flag, counts as below. A name rather than
    /// a version number: the version does not change from build to build.
    pub feature: &'static str,
    /// What the offending items are called.
    pub noun: &'static str,
    /// What a build below the floor would do with them.
    pub harm: &'static str,
    /// One project's offending items, one line each, names only and never a
    /// value. The database is open read-only.
    pub probe: fn(&Connection) -> Result<Vec<String>>,
}

/// A binary from before `inject` reads every vault wire as `read`.
pub const INJECT_WIRES: Floor = Floor {
    feature: "inject-wires",
    noun: "inject wire(s)",
    harm: "read inject wires as read (the node gets the whole vault and `secret get`)",
    probe: |conn| {
        Ok(board::inject_wires(conn)?
            .into_iter()
            .map(|w| format!("{} -> {} ({})", w.from, w.vault, w.names.join(", ")))
            .collect())
    },
};

pub const FLOORS: &[Floor] = &[INJECT_WIRES];

/// The explicit action a refusal names.
pub const OVERRIDE_COMMAND: &str = "wheeld update --override-rollback-floor";

/// One project that stands in the way of a rollback.
struct Blocker {
    project: String,
    /// The floor's items there, or why they could not be read.
    items: Result<Vec<String>, String>,
}

/// Every project with something below `floor`, or with a database that will not say.
fn blockers(data_dir: &Path, floor: &Floor) -> Vec<Blocker> {
    let unreadable = |project: String, why: std::io::Error| Blocker {
        project,
        items: Err(why.to_string()),
    };
    // Resolved first, so that opening a database can refuse every link under it
    // while a data directory reached through one still works.
    let entries = match data_dir
        .join("projects")
        .canonicalize()
        .and_then(std::fs::read_dir)
    {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => return vec![unreadable("*".into(), e)],
    };
    let mut out = Vec::new();
    for entry in entries {
        let dir = match entry {
            Ok(entry) => entry.path(),
            Err(e) => {
                out.push(unreadable("*".into(), e));
                continue;
            }
        };
        let project = dir
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let db = dir.join("wheel.db");
        match db.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => out.push(unreadable(project, e)),
            // A project owns its directory, and a link could name another's database.
            Ok(meta) if meta.is_symlink() => out.push(Blocker {
                project,
                items: Err("wheel.db is a symlink".into()),
            }),
            Ok(_) => {
                let items = read(&db, floor).map_err(|e| format!("{e:#}"));
                if !matches!(&items, Ok(i) if i.is_empty()) {
                    out.push(Blocker { project, items });
                }
            }
        }
    }
    out.sort_by(|a, b| a.project.cmp(&b.project));
    out
}

fn read(db: &Path, floor: &Floor) -> Result<Vec<String>> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let conn = Connection::open_with_flags(db, flags)?;
    // The file is a project's to write: trust nothing its schema asks for.
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    (floor.probe)(&conn)
}

/// One line per item, and per database that could not be read.
fn listing(floor: &Floor, blockers: &[Blocker]) -> String {
    let mut out = String::new();
    for blocker in blockers {
        match &blocker.items {
            Ok(items) => {
                out += &format!(
                    "\n  project {}: {} {}",
                    blocker.project,
                    items.len(),
                    floor.noun
                );
                for item in items {
                    out += &format!("\n    {item}");
                }
            }
            Err(why) => out += &format!("\n  project {}: unreadable: {why}", blocker.project),
        }
    }
    out
}

/// Why a build below the floors in `below` may not be put back, or `None` if it may.
pub fn refusal(data_dir: &Path, target: &str, below: &[Floor]) -> Option<String> {
    let mut out = Vec::new();
    for floor in below {
        let blockers = blockers(data_dir, floor);
        if blockers.is_empty() {
            continue;
        }
        let count: usize = blockers
            .iter()
            .filter_map(|b| b.items.as_ref().ok())
            .map(Vec::len)
            .sum();
        let unreadable = blockers.iter().filter(|b| b.items.is_err()).count();
        let mut why = format!(
            "rollback floor: the target {target} is below the floor, the first build with \
             {}, and would {}: {count} {}",
            floor.feature, floor.harm, floor.noun
        );
        if unreadable > 0 {
            why += &format!(" ({unreadable} project database(s) could not be read and count too)");
        }
        out.push(why + &listing(floor, &blockers));
    }
    (!out.is_empty()).then(|| out.join("\n"))
}

/// Everything below any floor, one paragraph per floor.
fn affected(data_dir: &Path) -> String {
    let mut out = String::new();
    for floor in FLOORS {
        let blockers = blockers(data_dir, floor);
        if !blockers.is_empty() {
            out += &format!("\n  would {}:{}", floor.harm, listing(floor, &blockers));
        }
    }
    out
}

fn digest(listing: &str) -> String {
    format!("{:x}", Sha256::digest(listing.as_bytes()))
}

/// The operator's explicit override: says what it will widen, records who asked,
/// and is good for one rollback over exactly that, within [`OVERRIDE_TTL_SECS`].
pub fn allow_once(data_dir: &Path, out: &mut impl Write) -> Result<()> {
    // SAFETY: getuid takes no arguments and cannot fail.
    let uid = unsafe { libc::getuid() };
    let issued = super::state::now();
    let actor = format!("uid={uid} at={issued}");
    let affected = affected(data_dir);
    record(data_dir, &format!("{actor} override requested{affected}"))?;
    if affected.is_empty() {
        clear_override(data_dir);
        writeln!(
            out,
            "nothing stands below a floor: a rollback needs no override"
        )?;
        return Ok(());
    }
    let file = format!("{actor}\n{issued}\n{}\n", digest(&affected));
    std::fs::write(override_path(data_dir), file).context("recording the override")?;
    writeln!(
        out,
        "WARNING: the next rollback will be allowed, and the older build:{affected}\n\
         This holds for one hour, and only while that list stays the same. Restart wheeld to roll \
         back a build that is failing."
    )?;
    Ok(())
}

/// Spend the override: who gave it, or why it does not count. `None` if there is
/// none.
pub fn take_override(data_dir: &Path) -> Option<Result<String, &'static str>> {
    let path = override_path(data_dir);
    let file = std::fs::read_to_string(&path).ok()?;
    // One that cannot be removed would stay good forever, so it is not good.
    if std::fs::remove_file(&path).is_err() {
        return Some(Err("it could not be removed"));
    }
    let mut lines = file.lines();
    let (Some(actor), Some(issued), Some(listed)) = (lines.next(), lines.next(), lines.next())
    else {
        return Some(Err("it is not a complete override"));
    };
    let age = issued
        .parse()
        .ok()
        .and_then(|at| super::state::now().checked_sub(at));
    if age.is_none_or(|age| age > OVERRIDE_TTL_SECS) {
        return Some(Err("it is more than an hour old, or undated"));
    }
    if digest(&affected(data_dir)) != listed {
        return Some(Err("what it listed has changed since it was given"));
    }
    Some(Ok(actor.to_string()))
}

/// An override is for the build the operator saw fail, never a later one.
pub fn clear_override(data_dir: &Path) {
    let _ = std::fs::remove_file(override_path(data_dir));
}

fn override_path(data_dir: &Path) -> PathBuf {
    data_dir.join("update").join("rollback-override")
}

/// Append to the record of overrides.
pub fn record(data_dir: &Path, line: &str) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = data_dir.join("update");
    std::fs::create_dir_all(&dir)?;
    let log = dir.join("rollback-overrides.log");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&log)
        .with_context(|| format!("opening {}", log.display()))?;
    writeln!(file, "{line}").with_context(|| format!("recording in {}", log.display()))
}
