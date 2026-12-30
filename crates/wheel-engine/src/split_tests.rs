// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Unprivileged, so every id is the test's own: what these hold is which
//! differences refuse the boot.

use std::os::unix::fs::symlink;

use super::*;
use wheel_kernel::spawn::{NodeUid, SystemUid};

fn own_ids() -> (u32, u32) {
    // SAFETY: neither call takes arguments or can fail.
    unsafe { (libc::geteuid(), libc::getegid()) }
}

fn mine(_: Owner) -> (u32, u32) {
    own_ids()
}

/// Every directory the host's root step makes, with its mode.
fn hosted(data: &Path, scratch: &Path) -> Vec<(PathBuf, u32)> {
    layout::HOST_DIRS
        .iter()
        .map(|dir| (data.join(dir.name), dir.mode))
        .chain([(scratch.to_path_buf(), layout::PROJECT_SCRATCH.mode)])
        .collect()
}

struct Temp(PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Project {
    _root: Temp,
    data: PathBuf,
    scratch: PathBuf,
}

/// A project as the host's root step leaves it.
fn project() -> Project {
    let root = Temp(std::env::temp_dir().join(format!("wheel-split-{}", uuid::Uuid::new_v4())));
    std::fs::create_dir(&root.0).unwrap();
    let data = root.0.join("data");
    let scratch = root.0.join("scratch");
    // Root-most first, so each child's parent is already there.
    for (path, mode) in hosted(&data, &scratch) {
        std::fs::create_dir_all(&path).unwrap();
        set_mode(&path, mode);
    }
    Project {
        _root: root,
        data,
        scratch,
    }
}

impl Project {
    fn prepare(&self) -> Result<(), BootRefusal> {
        prepare_layout(&self.data, &self.scratch, &mine)
    }

    fn refused_path(&self) -> PathBuf {
        use LayoutError::*;
        match self.prepare() {
            Err(BootRefusal::Database { path, .. }) => path,
            Err(BootRefusal::Directory(
                Symlink { path }
                | NotADir { path }
                | WrongOwner { path, .. }
                | WrongGroup { path, .. }
                | WrongMode { path, .. }
                | Unreadable { path, .. },
            )) => path,
            other => panic!("expected a layout refusal, got {other:?}"),
        }
    }
}

fn mode_of(path: &Path) -> u32 {
    std::fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
}

#[test]
fn a_prepared_project_boots_and_gets_the_engines_own_directories() {
    let project = project();
    project.prepare().unwrap();
    project.prepare().unwrap();
    for (rel, mode) in OWN_DIRS {
        assert_eq!(mode_of(&project.data.join(rel)), mode, "{rel}");
    }
}

#[test]
fn any_wrong_mode_refuses_and_is_left_as_found() {
    let count = hosted(Path::new("d"), Path::new("s")).len();
    for index in 0..count {
        let project = project();
        let (path, _) = hosted(&project.data, &project.scratch).swap_remove(index);
        // Still enterable, so that what is refused is this directory.
        set_mode(&path, 0o777);
        assert_eq!(
            project.refused_path(),
            path.components().collect::<PathBuf>()
        );
        assert_eq!(mode_of(&path), 0o777, "{}", path.display());
    }
}

#[test]
fn a_directory_the_host_did_not_make_is_not_made_here() {
    let project = project();
    let creds = project.data.join("creds");
    std::fs::remove_dir(&creds).unwrap();
    assert_eq!(project.refused_path(), creds);
    assert!(!creds.exists());
}

#[test]
fn a_planted_symlink_is_refused_not_followed() {
    for rel in ["creds", "scripts", "chest"] {
        let project = project();
        let path = project.data.join(rel);
        if path.exists() {
            std::fs::remove_dir(&path).unwrap();
        }
        symlink(&project.scratch, &path).unwrap();
        assert_eq!(project.refused_path(), path);
    }
}

#[test]
fn a_directory_owned_by_another_uid_refuses() {
    let project = project();
    let other_builder = |owner| {
        let (uid, gid) = own_ids();
        match owner {
            Owner::System(SystemUid::Builder) => (uid + 1, gid),
            _ => (uid, gid),
        }
    };
    let refused = prepare_layout(&project.data, &project.scratch, &other_builder);
    assert!(
        matches!(
            &refused,
            Err(BootRefusal::Directory(LayoutError::WrongOwner { path, .. }))
                if path.ends_with("builder-run")
        ),
        "{refused:?}"
    );
}

#[test]
fn the_database_is_tightened_to_the_engine_alone() {
    let project = project();
    for name in ["wheel.db", "wheel.db-wal", "wheel.db-shm"] {
        let path = project.data.join(name);
        std::fs::write(&path, b"").unwrap();
        set_mode(&path, 0o644);
    }
    project.prepare().unwrap();
    for name in ["wheel.db", "wheel.db-wal", "wheel.db-shm"] {
        assert_eq!(mode_of(&project.data.join(name)), 0o600, "{name}");
    }
}

#[test]
fn a_database_an_agent_could_have_written_refuses() {
    let writable = project();
    let db = writable.data.join("wheel.db");
    std::fs::write(&db, b"").unwrap();
    set_mode(&db, 0o620);
    assert_eq!(writable.refused_path(), db);

    let linked = project();
    let db = linked.data.join("wheel.db");
    std::fs::write(&db, b"").unwrap();
    std::fs::hard_link(&db, linked.data.join("kept-by-someone")).unwrap();
    assert_eq!(linked.refused_path(), db);

    let symlinked = project();
    let db = symlinked.data.join("wheel.db");
    symlink(symlinked.data.join("elsewhere"), &db).unwrap();
    assert_eq!(symlinked.refused_path(), db);
}

#[test]
fn only_exactly_setuid_and_setgid_pass() {
    let status = |eff: &str| format!("Name:\tx\nCapPrm:\tffffffff\nCapEff:\t{eff}\n");
    check_capabilities(&status("00000000000000c0")).unwrap();
    for eff in [
        "0000000000000000",
        "0000000000000040",
        "0000000000000080",
        "00000000000000c1",
        "000001ffffffffff",
    ] {
        assert!(
            matches!(
                check_capabilities(&status(eff)),
                Err(BootRefusal::Capabilities(_))
            ),
            "{eff}"
        );
    }
    assert!(matches!(
        check_capabilities("Name:\tx\n"),
        Err(BootRefusal::CapabilitiesUnknown)
    ));
}

#[test]
fn hardlink_protection_must_be_on() {
    check_hardlinks("1\n").unwrap();
    for off in ["0\n", "", "2"] {
        assert!(check_hardlinks(off).is_err(), "{off:?}");
    }
}

#[test]
fn a_dumpable_engine_is_refused() {
    check_dumpable(0).unwrap();
    for flag in [1, 2, -1] {
        assert!(check_dumpable(flag).is_err(), "{flag}");
    }
}

/// Criterion 8: the control-plane bearer and the vault key never follow a child.
#[test]
fn a_child_is_given_neither_engine_secret() {
    for name in ["WHEEL_ENGINE_SECRET", "WHEEL_VAULT_KEY"] {
        std::env::set_var(name, "must-not-travel");
    }
    let me = NodeUid::for_slot(0).unwrap();
    let cmd = wheel_kernel::spawn::child_command("true", me, Path::new("/"));
    let leaked: Vec<_> = cmd
        .as_std()
        .get_envs()
        .filter(|(_, value)| value.is_some_and(|v| v == "must-not-travel"))
        .collect();
    assert!(leaked.is_empty(), "{leaked:?}");
}

#[test]
fn only_this_projects_scratch_directory_is_accepted() {
    let block = UidBlock::new(20000, 64).unwrap();
    assert!(check_scratch_name(block, Path::new("/tmp/wheel-scratch/20000")).is_ok());
    for other in [
        // Another project's.
        "/tmp/wheel-scratch/20064",
        "/tmp/wheel-scratch/20000/",
        "/tmp/wheel-scratch/20000/.",
        "/tmp/wheel-scratch/20064/../20000",
        "/tmp/wheel-scratch",
        "/var/tmp/wheel-scratch/20000",
    ] {
        let why = check_scratch_name(block, Path::new(other)).unwrap_err();
        assert!(
            why.to_string().contains("scratch_root_untrusted"),
            "{other}: {why}"
        );
    }
}
