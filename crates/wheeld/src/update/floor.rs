// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The rollback floor (task 31): a binary from before `inject` reads every vault
//! wire as `read`, which hands a node its whole vault and `secret get`. So
//! while any such wire exists, only a binary that knows the mode may be put
//! back. The newer binary is the one rolling back, so it does the refusing.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use wheel_engine::db::board::{self, InjectWire};

/// What `wheeld --features` prints for a build that honours `inject`. A build
/// that predates the flag refuses the argument, and so counts as below.
pub const INJECT_WIRES: &str = "inject-wires";
pub const FEATURES: &[&str] = &[INJECT_WIRES];

/// The explicit action a refusal names.
pub const OVERRIDE_COMMAND: &str = "wheeld update --override-rollback-floor";

/// One project that stands in the way of a rollback.
struct Blocker {
    project: String,
    /// Its `inject` wires, or why they could not be read.
    wires: Result<Vec<InjectWire>, String>,
}

/// Every project with an `inject` wire, or with a database that will not say.
fn blockers(data_dir: &Path) -> Vec<Blocker> {
    let projects = data_dir.join("projects");
    let unreadable = |project: String, why: std::io::Error| Blocker {
        project,
        wires: Err(why.to_string()),
    };
    let entries = match std::fs::read_dir(&projects) {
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
        match db.try_exists() {
            Ok(false) => continue,
            Err(e) => out.push(unreadable(project, e)),
            Ok(true) => {
                let wires = read(&db).map_err(|e| format!("{e:#}"));
                if !matches!(&wires, Ok(w) if w.is_empty()) {
                    out.push(Blocker { project, wires });
                }
            }
        }
    }
    out.sort_by(|a, b| a.project.cmp(&b.project));
    out
}

fn read(db: &Path) -> Result<Vec<InjectWire>> {
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    board::inject_wires(&conn)
}

/// One line per affected wire, and per database that could not be read.
/// Names only, never a value.
fn listing(blockers: &[Blocker]) -> String {
    let mut out = String::new();
    for blocker in blockers {
        match &blocker.wires {
            Ok(wires) => {
                out += &format!(
                    "\n  project {}: {} inject wire(s)",
                    blocker.project,
                    wires.len()
                );
                for w in wires {
                    out += &format!("\n    {} -> {} ({})", w.from, w.vault, w.names.join(", "));
                }
            }
            Err(why) => out += &format!("\n  project {}: unreadable: {why}", blocker.project),
        }
    }
    out
}

/// Why a build without `inject` may not be put back, or `None` if it may.
pub fn refusal(data_dir: &Path, target: &str) -> Option<String> {
    let blockers = blockers(data_dir);
    if blockers.is_empty() {
        return None;
    }
    let count: usize = blockers
        .iter()
        .filter_map(|b| b.wires.as_ref().ok())
        .map(Vec::len)
        .sum();
    let unreadable = blockers.iter().filter(|b| b.wires.is_err()).count();
    let mut out = format!(
        "rollback floor: the target {target} is below the floor, the first build with \
         {INJECT_WIRES}, and would read {count} inject wire(s) as read"
    );
    if unreadable > 0 {
        out += &format!(" ({unreadable} project database(s) could not be read and count too)");
    }
    Some(out + &listing(&blockers))
}

/// The operator's explicit override, good for one rollback: says what it will
/// widen, and records who asked.
pub fn allow_once(data_dir: &Path, out: &mut impl Write) -> Result<()> {
    // SAFETY: getuid takes no arguments and cannot fail.
    let uid = unsafe { libc::getuid() };
    let actor = format!("uid={uid} at={}", super::state::now());
    let affected = listing(&blockers(data_dir));
    record(data_dir, &format!("{actor} override requested{affected}"))?;
    std::fs::write(override_path(data_dir), &actor).context("recording the override")?;
    if affected.is_empty() {
        writeln!(out, "no inject wires: a rollback needs no override")?;
    } else {
        writeln!(
            out,
            "WARNING: the next rollback will be allowed, and the older build will read these \
             inject wires as read (the node gets the whole vault and `secret get`):{affected}\n\
             Restart wheeld to roll back a build that is failing."
        )?;
    }
    Ok(())
}

/// Spend the override, returning who gave it.
pub fn take_override(data_dir: &Path) -> Option<String> {
    let path = override_path(data_dir);
    let actor = std::fs::read_to_string(&path).ok()?;
    // One that cannot be removed would stay good forever, so it is not good.
    std::fs::remove_file(&path).ok()?;
    Some(actor)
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
