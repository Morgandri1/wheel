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
use rusqlite::{Connection, OpenFlags};
use wheel_kernel::db::board;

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
    let projects = data_dir.join("projects");
    let unreadable = |project: String, why: std::io::Error| Blocker {
        project,
        items: Err(why.to_string()),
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
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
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

/// The operator's explicit override, good for one rollback: says what it will
/// widen, and records who asked.
pub fn allow_once(data_dir: &Path, out: &mut impl Write) -> Result<()> {
    // SAFETY: getuid takes no arguments and cannot fail.
    let uid = unsafe { libc::getuid() };
    let actor = format!("uid={uid} at={}", super::state::now());
    let mut affected = String::new();
    for floor in FLOORS {
        let blockers = blockers(data_dir, floor);
        if !blockers.is_empty() {
            affected += &format!("\n  would {}:{}", floor.harm, listing(floor, &blockers));
        }
    }
    record(data_dir, &format!("{actor} override requested{affected}"))?;
    std::fs::write(override_path(data_dir), &actor).context("recording the override")?;
    if affected.is_empty() {
        writeln!(
            out,
            "nothing stands below a floor: a rollback needs no override"
        )?;
    } else {
        writeln!(
            out,
            "WARNING: the next rollback will be allowed, and the older build:{affected}\n\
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
