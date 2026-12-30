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
use wheel_kernel::spawn::UidBlock;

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

fn engine_uid() -> u32 {
    // SAFETY: geteuid takes no arguments and cannot fail.
    unsafe { libc::geteuid() }
}

/// Whether a child can change a file or directory with this owner and mode. Only root and the
/// engine are known not to be an agent: any other owner counts, whatever the mode, since it can
/// change the mode back. Any group or world write bit counts, sticky or not.
fn writable(owner: u32, mode: u32, engine: u32) -> bool {
    (owner != 0 && owner != engine) || mode & 0o022 != 0
}

/// The first of `path` and its ancestors that a child can change, following links
/// and also looking along the path as written. What does not exist yet is judged
/// by the directories that would hold it.
fn first_writable(path: &Path, engine: u32) -> Result<Option<PathBuf>, String> {
    first_writable_by(path, engine, |step| {
        std::fs::metadata(step).map(|m| (m.uid(), m.mode()))
    })
}

/// Where the deepest part of `path` that exists really is. A link that leads
/// nowhere is refused: whoever can create its target chooses what it names.
fn resolved_existing(path: &Path) -> Result<PathBuf, String> {
    for step in path.ancestors().filter(|p| !p.as_os_str().is_empty()) {
        match step.canonicalize() {
            Ok(real) => return Ok(real),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if std::fs::symlink_metadata(step).is_ok() {
                    return Err(format!("{} is a link to nothing", step.display()));
                }
            }
            Err(e) => return Err(format!("{} cannot be checked: {e}", step.display())),
        }
    }
    Err(format!("{} cannot be resolved", path.display()))
}

/// [`first_writable`] with the owner and mode of each step read by `stat`.
fn first_writable_by(
    path: &Path,
    engine: u32,
    stat: impl Fn(&Path) -> std::io::Result<(u32, u32)>,
) -> Result<Option<PathBuf>, String> {
    let resolved = resolved_existing(path)?;
    for chain in [path, resolved.as_path()] {
        for step in chain.ancestors().filter(|p| !p.as_os_str().is_empty()) {
            match stat(step) {
                Ok((owner, mode)) if writable(owner, mode, engine) => {
                    return Ok(Some(step.to_path_buf()))
                }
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

/// The mode the board database must have: the engine's alone, to read as much
/// as to write.
fn private(cfg: &Config) -> [(PathBuf, u32); 3] {
    board_files(cfg).map(|file| (file, 0o600))
}

/// Why the written-out scripts cannot be trusted: `scripts/`, its run
/// directories and their files must be `engine`'s and writable by nobody else,
/// and `scripts/` itself at most traversable by others.
fn scripts_untrusted(scripts: &Path, engine: u32) -> Option<String> {
    let mut left = vec![scripts.to_path_buf()];
    while let Some(path) = left.pop() {
        let unchecked = |e| format!("{} cannot be checked: {e}", path.display());
        let found = match std::fs::symlink_metadata(&path) {
            Ok(found) => found,
            // A run that has just ended took it away.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Some(unchecked(e)),
        };
        let mode = found.mode() & 0o777;
        let others_may = if path == scripts { 0o066 } else { 0o022 };
        if found.file_type().is_symlink() || found.uid() != engine || mode & others_may != 0 {
            return Some(format!(
                "{} must be the engine's own and no one else's to change, not uid {} mode {mode:04o}",
                path.display(),
                found.uid()
            ));
        }
        if found.is_dir() {
            match std::fs::read_dir(&path) {
                Ok(entries) => {
                    for entry in entries {
                        match entry {
                            Ok(entry) => left.push(entry.path()),
                            Err(e) => return Some(unchecked(e)),
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Some(unchecked(e)),
            }
        }
    }
    None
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

/// What `node` would load from above the run directory: it looks for modules,
/// and for how to read a file, in every ancestor of the file it runs.
fn loadable_above(scripts: &Path) -> Option<String> {
    let resolved = scripts.canonicalize().ok();
    for chain in std::iter::once(scripts).chain(resolved.as_deref()) {
        for step in chain.ancestors().filter(|p| !p.as_os_str().is_empty()) {
            for name in ["node_modules", "package.json"] {
                let found = step.join(name);
                match std::fs::symlink_metadata(&found) {
                    Ok(_) => return Some(format!("{} would be read by a run", found.display())),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Some(format!("{} cannot be checked: {e}", found.display())),
                }
            }
        }
    }
    None
}

/// Why a trusted script may not run here: there is no uid split, something it
/// would read its code from is writable by a child, the board is open to more
/// than the engine, the scripts are not the engine's to change alone, or
/// something above them would be loaded.
pub(crate) fn trusted_refusal(cfg: &Config, block: Option<UidBlock>) -> Option<String> {
    if block.is_none() {
        return Some(
            "agents run as the engine's own uid (isolation: shared_uid), so they can change \
             whatever it can"
                .into(),
        );
    };
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    refusal_of(
        &read_by_a_run(cfg, &path_var),
        &private(cfg),
        &cfg.scripts_dir(),
        engine_uid(),
    )
}

/// Every check [`trusted_refusal`] makes under a split, over what it is given.
fn refusal_of(
    read: &[PathBuf],
    private: &[(PathBuf, u32)],
    scripts: &Path,
    engine: u32,
) -> Option<String> {
    refusal_over(read, engine)
        .or_else(|| {
            private
                .iter()
                .find_map(|(path, mode)| wrong_mode(path, *mode))
        })
        .or_else(|| scripts_untrusted(scripts, engine))
        .or_else(|| loadable_above(scripts))
}

fn refusal_over(paths: &[PathBuf], engine: u32) -> Option<String> {
    paths.iter().find_map(|path| {
        let why = match first_writable(path, engine) {
            Ok(None) => return None,
            Ok(Some(step)) => format!(
                "{} is writable by a child's uid, so an agent can change {}",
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
    fn a_childs_ownership_or_a_shared_write_bit_makes_a_path_writable() {
        for (owner, mode, can) in [
            (1000, 0o700, false),
            (0, 0o755, false),
            (999, 0o700, true),
            (1064, 0o700, true),
            (5000, 0o755, true),
            (1001, 0o500, true),
            (1002, 0o500, true),
            (1063, 0o500, true),
            (0, 0o775, true),
            (0, 0o1777, true),
            (1000, 0o720, true),
        ] {
            assert_eq!(writable(owner, mode, 1000), can, "{owner} {mode:o}");
        }
    }

    #[test]
    fn a_writable_ancestor_is_found_and_named() {
        let dir = std::env::temp_dir().join(format!("wheel-gate-{}", uuid::Uuid::new_v4()));
        let open = dir.join("open");
        std::fs::create_dir_all(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();

        let why = refusal_over(&[open.join("not-yet/scripts")], engine_uid()).unwrap();

        std::fs::remove_dir_all(&dir).unwrap();
        assert!(
            why.starts_with(&format!("{} is writable", open.display())),
            "{why}"
        );
    }

    #[test]
    fn a_path_only_root_can_change_passes() {
        assert_eq!(
            refusal_over(&[PathBuf::from("/usr/bin")], engine_uid()),
            None
        );
    }

    #[test]
    fn nothing_above_the_scripts_may_be_loadable() {
        let dir = std::env::temp_dir().join(format!("wheel-gate-{}", uuid::Uuid::new_v4()));
        let scripts = dir.join("data/scripts");
        std::fs::create_dir_all(&scripts).unwrap();
        assert_eq!(loadable_above(&scripts), None);
        for name in ["node_modules", "package.json"] {
            let planted = dir.join(name);
            std::fs::create_dir(&planted).unwrap();
            let why = loadable_above(&scripts).unwrap();
            assert!(why.starts_with(&planted.display().to_string()), "{why}");
            std::fs::remove_dir(&planted).unwrap();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn trusted_needs_a_uid_split() {
        let state = crate::api::test_state();
        let why = trusted_refusal(&state.cfg, None).unwrap();
        assert!(why.contains("shared_uid"), "{why}");
    }

    #[test]
    fn the_board_must_be_the_engines_alone() {
        let state = crate::api::test_state();
        let wanted = private(&state.cfg);
        let db = state.cfg.db_path().display().to_string();
        assert_eq!(
            wanted,
            [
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
    fn the_scripts_may_be_traversed_and_read_but_changed_by_the_engine_alone() {
        let scripts = std::env::temp_dir().join(format!("wheel-gate-{}", uuid::Uuid::new_v4()));
        let engine = engine_uid();
        assert_eq!(scripts_untrusted(&scripts, engine), None, "not created yet");
        let run = scripts.join("node/run");
        std::fs::create_dir_all(&run).unwrap();
        let file = run.join("main.py");
        std::fs::write(&file, "x").unwrap();
        let set = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        for (path, mode) in [
            (&scripts, 0o711),
            (&scripts.join("node"), 0o755),
            (&run, 0o755),
            (&file, 0o644),
        ] {
            set(path, mode);
        }
        assert_eq!(scripts_untrusted(&scripts, engine), None);
        assert!(scripts_untrusted(&scripts, engine + 1).is_some(), "owner");

        for (path, open, shut) in [
            (&scripts, 0o755, 0o700),
            (&run, 0o775, 0o755),
            (&file, 0o646, 0o644),
        ] {
            set(path, open);
            let why = scripts_untrusted(&scripts, engine);
            assert!(why.is_some(), "{open:o}");
            set(path, shut);
        }
        std::os::unix::fs::symlink("/etc/hosts", run.join("planted")).unwrap();
        assert!(scripts_untrusted(&scripts, engine).is_some(), "a link");
        std::fs::remove_dir_all(&scripts).unwrap();
    }

    #[test]
    fn a_runs_home_is_nowhere_an_agent_can_write() {
        assert!(!Path::new(RUN_HOME).exists());
        assert_eq!(refusal_over(&[PathBuf::from(RUN_HOME)], engine_uid()), None);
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

    fn fresh(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wheel-gate-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    /// Only the link's target is writable here, so nothing but the resolved chain can find it.
    #[test]
    fn what_a_link_points_into_is_checked_too() {
        let dir = fresh("link");
        let (target, link) = (dir.join("open"), dir.join("link"));
        std::fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        // A path is only resolved when it exists.
        std::fs::write(target.join("python3"), "").unwrap();

        let found = first_writable_by(&link.join("python3"), 1, |step| {
            Ok((0, if step == target { 0o777 } else { 0o755 }))
        });

        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(found, Ok(Some(target)));
    }

    #[test]
    fn a_missing_file_under_a_link_into_a_writable_directory_is_refused() {
        let dir = fresh("missing-under-link");
        let (target, link) = (dir.join("open"), dir.join("link"));
        std::fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let found = first_writable_by(&link.join("not-yet/python3"), 1, |step| {
            Ok((0, if step == target { 0o777 } else { 0o755 }))
        });

        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(found, Ok(Some(target)));
    }

    #[test]
    fn a_link_to_nothing_is_refused() {
        let dir = fresh("dangling");
        let link = dir.join("link");
        std::os::unix::fs::symlink(dir.join("absent"), &link).unwrap();

        let why = first_writable_by(&link.join("python3"), 1, |_| Ok((0, 0o755))).unwrap_err();

        std::fs::remove_dir_all(&dir).unwrap();
        assert!(why.ends_with("is a link to nothing"), "{why}");
    }

    #[test]
    fn an_ancestor_that_cannot_be_read_refuses() {
        let why = first_writable_by(Path::new("/shut/python3"), 1, |step| {
            if step == Path::new("/shut") {
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            Ok((0, 0o755))
        })
        .unwrap_err();
        assert!(why.starts_with("/shut cannot be checked"), "{why}");
    }

    /// With nothing a child can write, the board's mode and the scripts' are still judged.
    #[test]
    fn an_open_board_or_open_scripts_refuse_on_their_own() {
        let dir = fresh("modes");
        let (db, scripts) = (dir.join("wheel.db"), dir.join("scripts"));
        std::fs::write(&db, "x").unwrap();
        std::fs::create_dir(&scripts).unwrap();
        let mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        let why = || refusal_of(&[], &[(db.clone(), 0o600)], &scripts, engine_uid());

        mode(&db, 0o644);
        mode(&scripts, 0o700);
        let open_board = why().unwrap();
        mode(&db, 0o600);
        mode(&scripts, 0o755);
        let open_scripts = why().unwrap();
        mode(&scripts, 0o700);
        let closed = why();
        let planted = dir.join("node_modules");
        std::fs::create_dir(&planted).unwrap();
        let loadable = why().unwrap();

        std::fs::remove_dir_all(&dir).unwrap();
        assert!(open_board.contains("is mode 0644"), "{open_board}");
        assert!(open_scripts.contains("mode 0755"), "{open_scripts}");
        assert_eq!(closed, None);
        assert!(
            loadable.starts_with(&planted.display().to_string()),
            "{loadable}"
        );
    }
}
