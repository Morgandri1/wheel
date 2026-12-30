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
    set_mode(&root.0, layout::SCRATCH_ROOT_MODE);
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
        prepare_layout(&self.data, &self.scratch, &mine, own_ids())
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
    let refused = prepare_layout(&project.data, &project.scratch, &other_builder, own_ids());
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
fn a_well_formed_directory_under_a_parent_of_the_wrong_owner_refuses() {
    let project = project();
    let (uid, gid) = own_ids();
    let refused = prepare_layout(&project.data, &project.scratch, &mine, (uid + 1, gid));
    assert!(
        matches!(
            &refused,
            Err(BootRefusal::Directory(LayoutError::WrongOwner { path, .. }))
                if Some(path.as_path()) == project.scratch.parent()
        ),
        "{refused:?}"
    );
}

#[test]
fn every_database_file_must_be_private_to_the_engine() {
    for name in DATABASE_FILES {
        let private = project();
        let path = private.data.join(name);
        std::fs::write(&path, b"").unwrap();
        set_mode(&path, 0o600);
        private.prepare().unwrap();

        // Readable by others is enough: nothing is tightened in place.
        set_mode(&path, 0o644);
        assert_eq!(private.refused_path(), path, "{name}");
        assert_eq!(mode_of(&path), 0o644, "{name}");

        set_mode(&path, 0o600);
        std::fs::hard_link(&path, private.data.join("kept-by-someone")).unwrap();
        assert_eq!(private.refused_path(), path, "{name}");
    }
}

#[test]
fn a_data_directory_that_is_a_link_is_refused_before_it_is_resolved() {
    let project = project();
    check_data_dir_is_no_link(&project.data).unwrap();
    let link = project.scratch.join("data");
    symlink(&project.data, &link).unwrap();
    for spelled in [link.clone(), link.join("")] {
        assert!(check_data_dir_is_no_link(&spelled).is_err(), "{spelled:?}");
    }
    set_mode(&project.data, 0o755);
    assert_eq!(project.refused_path(), project.data.join(""));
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

#[test]
fn a_split_engine_listens_on_tcp_only_as_the_docker_entry() {
    let tcp = |addr: &str| ListenAddr::Tcp(addr.into());
    check_listen(&ListenAddr::Unix("/run/e.sock".into()), None).unwrap();
    check_listen(&tcp("0.0.0.0:7000"), Some("docker")).unwrap();
    for (addr, entry) in [
        ("0.0.0.0:7000", None),
        ("0.0.0.0:7000", Some("process")),
        ("0.0.0.0:7001", Some("docker")),
        ("127.0.0.1:7000", Some("docker")),
    ] {
        let why = check_listen(&tcp(addr), entry).unwrap_err();
        assert!(why.to_string().contains("listen_refused"), "{why}");
    }
}

#[test]
fn any_supplementary_group_refuses() {
    check_groups("Name:\tx\nGroups:\t\n").unwrap();
    check_groups("Groups:\t \n").unwrap();
    for status in ["Groups:\t20001 \n", "Groups:\t0\n", "Name:\tx\n"] {
        let why = check_groups(status).unwrap_err();
        assert!(why.to_string().contains("groups_wrong"), "{why}");
    }
}
