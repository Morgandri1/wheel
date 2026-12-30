// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! What has to hold for `WHEEL_SCRIPT_EXEC=trusted`: only an agent the operator
//! flagged may author a script, and no agent may rewrite on disk what a run
//! reads. Trusting a script's author means nothing if anyone can be its author.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use axum::http::StatusCode;
use wheel_board::Node;

use super::{ApiError, ApiResult};
use crate::config::Config;

/// The one door for an agent's token to create or change a script's source.
/// Nothing under `/v1/cli` can do either today; whatever first does calls this.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn require_may_write_scripts(caller: &Node) -> ApiResult<()> {
    if caller
        .config
        .as_agent()
        .is_some_and(|a| a.may_write_scripts)
    {
        return Ok(());
    }
    Err(ApiError::new(
        StatusCode::FORBIDDEN,
        "wire_denied",
        "may_write_scripts",
    ))
}

/// A run's HOME: nothing is there, and only root could put something there.
pub(crate) const RUN_HOME: &str = "/nonexistent";

/// The uid agents and scripts run as. The engine drops to no other one for
/// either, so it is its own, and it owns everything it writes.
pub(crate) fn agent_uid() -> u32 {
    // SAFETY: geteuid takes no arguments and cannot fail.
    unsafe { libc::geteuid() }
}

/// Whether `uid` can change a file or directory with this owner and mode. An
/// owner counts whatever the mode, since it can change the mode back. Any group
/// or world write bit counts, sticky or not.
fn writable(owner: u32, mode: u32, uid: u32) -> bool {
    uid == 0 || owner == uid || mode & 0o022 != 0
}

/// The first of `path` and its ancestors that `uid` can change, following links
/// and also looking along the path as written. What does not exist yet is judged
/// by the directories that would hold it.
fn first_writable(path: &Path, uid: u32) -> Result<Option<PathBuf>, String> {
    let resolved = path.canonicalize().ok();
    for chain in std::iter::once(path).chain(resolved.as_deref()) {
        for step in chain.ancestors().filter(|p| !p.as_os_str().is_empty()) {
            match std::fs::metadata(step) {
                Ok(m) if writable(m.uid(), m.mode(), uid) => return Ok(Some(step.to_path_buf())),
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("{} cannot be checked: {e}", step.display())),
            }
        }
    }
    Ok(None)
}

/// The database and the two files sqlite keeps beside it.
fn board_files(cfg: &Config) -> [PathBuf; 3] {
    ["", "-wal", "-shm"].map(|suffix| {
        let mut name = cfg.db_path().into_os_string();
        name.push(suffix);
        PathBuf::from(name)
    })
}

/// Everything a run takes its code from: the board that holds the source, where
/// it is written out, and every place an interpreter is looked up.
fn read_by_a_run(cfg: &Config, path_var: &std::ffi::OsStr) -> Vec<PathBuf> {
    let mut paths = board_files(cfg).to_vec();
    paths.extend([cfg.scripts_dir(), PathBuf::from(RUN_HOME)]);
    for dir in std::env::split_paths(path_var) {
        for program in ["python3", "node"] {
            let found = dir.join(program);
            if found.exists() {
                paths.push(found);
            }
        }
        paths.push(dir);
    }
    paths
}

/// The mode the board database and the scripts directory must have: the engine's
/// alone, to read as much as to write.
fn private(cfg: &Config) -> [(PathBuf, u32); 4] {
    let [db, wal, shm] = board_files(cfg);
    [
        (cfg.scripts_dir(), 0o700),
        (db, 0o600),
        (wal, 0o600),
        (shm, 0o600),
    ]
}

/// What does not exist yet passes: the engine creates it, and is checked again
/// before the next run.
fn wrong_mode(path: &Path, want: u32) -> Option<String> {
    match std::fs::metadata(path) {
        Ok(m) if m.mode() & 0o777 != want => Some(format!(
            "{} is mode {:04o}, and must be {want:04o}",
            path.display(),
            m.mode() & 0o777
        )),
        Ok(_) => None,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => Some(format!("{} cannot be checked: {e}", path.display())),
    }
}

/// Why a trusted script may not run here: something it would read its code from
/// is writable by `uid`, or the board or the scripts are open to more than the
/// engine.
pub(crate) fn trusted_refusal(cfg: &Config, uid: u32) -> Option<String> {
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    refusal_over(&read_by_a_run(cfg, &path_var), uid).or_else(|| {
        private(cfg)
            .iter()
            .find_map(|(path, mode)| wrong_mode(path, *mode))
    })
}

fn refusal_over(paths: &[PathBuf], uid: u32) -> Option<String> {
    paths.iter().find_map(|path| {
        let why = match first_writable(path, uid) {
            Ok(None) => return None,
            Ok(Some(step)) => format!(
                "{} is writable by the agents' uid {uid}, so an agent can change {}",
                step.display(),
                path.display()
            ),
            Err(why) => why,
        };
        Some(why)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use wheel_board::{AgentConfig, CtxConfig, NodeConfig, Position};

    fn node(config: NodeConfig) -> Node {
        Node::new(
            uuid::Uuid::new_v4(),
            "n".parse().unwrap(),
            Position::default(),
            config,
        )
    }

    #[test]
    fn only_a_flagged_agent_may_write_scripts() {
        let flagged = AgentConfig {
            may_write_scripts: true,
            ..AgentConfig::default()
        };
        assert!(require_may_write_scripts(&node(NodeConfig::Agent(flagged))).is_ok());

        for config in [
            NodeConfig::Agent(AgentConfig::default()),
            NodeConfig::Ctx(CtxConfig {
                markdown: String::new(),
            }),
        ] {
            let err = require_may_write_scripts(&node(config)).unwrap_err();
            assert_eq!(
                (err.0, err.1, err.2.as_str()),
                (StatusCode::FORBIDDEN, "wire_denied", "may_write_scripts")
            );
        }
    }

    #[test]
    fn ownership_or_a_shared_write_bit_makes_a_path_writable() {
        for (owner, mode, uid, can) in [
            (10, 0o500, 10, true),
            (0, 0o755, 10, false),
            (0, 0o775, 10, true),
            (0, 0o1777, 10, true),
            (99, 0o700, 10, false),
            (99, 0o700, 0, true),
        ] {
            assert_eq!(writable(owner, mode, uid), can, "{owner} {mode:o} {uid}");
        }
    }

    #[test]
    fn a_writable_ancestor_is_found_and_named() {
        let dir = std::env::temp_dir().join(format!("wheel-gate-{}", uuid::Uuid::new_v4()));
        let open = dir.join("open");
        std::fs::create_dir_all(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
        let someone_else = agent_uid() + 1;

        let why = refusal_over(&[open.join("not-yet/scripts")], someone_else).unwrap();

        std::fs::remove_dir_all(&dir).unwrap();
        assert!(
            why.starts_with(&format!("{} is writable", open.display())),
            "{why}"
        );
    }

    #[test]
    fn a_path_only_root_can_change_passes_for_another_uid() {
        assert_eq!(refusal_over(&[PathBuf::from("/usr/bin")], 54_321), None);
    }

    #[test]
    fn the_board_and_the_scripts_must_be_the_engines_alone() {
        let state = crate::api::test_state();
        let wanted = private(&state.cfg);
        let db = state.cfg.db_path().display().to_string();
        assert_eq!(
            wanted,
            [
                (state.cfg.scripts_dir(), 0o700),
                (PathBuf::from(&db), 0o600),
                (PathBuf::from(format!("{db}-wal")), 0o600),
                (PathBuf::from(format!("{db}-shm")), 0o600),
            ]
        );

        let file = std::env::temp_dir().join(format!("wheel-gate-{}", uuid::Uuid::new_v4()));
        assert_eq!(wrong_mode(&file, 0o600), None, "not created yet");
        std::fs::write(&file, "x").unwrap();
        for (mode, refused) in [(0o644, true), (0o660, true), (0o600, false)] {
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
            let why = wrong_mode(&file, 0o600);
            assert_eq!(why.is_some(), refused, "{mode:o}: {why:?}");
        }
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn a_runs_home_is_nowhere_an_agent_can_write() {
        assert!(!Path::new(RUN_HOME).exists());
        assert_eq!(refusal_over(&[PathBuf::from(RUN_HOME)], 54_321), None);
    }

    #[test]
    fn the_board_the_scripts_and_the_interpreters_are_all_checked() {
        let state = crate::api::test_state();
        let paths = read_by_a_run(&state.cfg, "/usr/bin".as_ref());
        for want in [
            state.cfg.db_path(),
            state.cfg.scripts_dir(),
            PathBuf::from("/usr/bin"),
            PathBuf::from("/usr/bin/python3"),
            PathBuf::from(RUN_HOME),
        ] {
            assert!(paths.contains(&want), "{want:?} in {paths:?}");
        }
    }
}
