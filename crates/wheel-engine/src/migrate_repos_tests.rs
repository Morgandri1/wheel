// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

use std::process::Command;

use super::*;

const URL: &str = "https://example.invalid/team/thing.git";

struct Fixture {
    data: PathBuf,
    agent: Agent,
    ws: PathBuf,
    store: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.data);
    }
}

fn git(at: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(at)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

/// A shared bare store with one agent's worktree holding work nothing else has.
fn fixture() -> Fixture {
    let made = std::env::temp_dir().join(format!("wheel-repos-{}", Uuid::new_v4()));
    std::fs::create_dir(&made).unwrap();
    let data = std::fs::canonicalize(made).unwrap();
    let origin = data.join("origin");
    std::fs::create_dir(&origin).unwrap();
    git(&origin, &["init", "-q", "-b", "main"]);
    std::fs::write(origin.join("tracked"), "one\n").unwrap();
    git(&origin, &["add", "tracked"]);
    git(&origin, &["commit", "-qm", "first"]);

    let store = store_dir(&data.join("repos"), URL);
    std::fs::create_dir_all(data.join("repos")).unwrap();
    git(
        &data,
        &[
            "clone",
            "-q",
            "--bare",
            "--no-hardlinks",
            "origin",
            store.to_str().unwrap(),
        ],
    );
    let ws = data.join("ws/one/thing");
    std::fs::create_dir_all(data.join("ws/one")).unwrap();
    git(
        &store,
        &["worktree", "add", "-q", "-b", "mine", ws.to_str().unwrap()],
    );
    std::fs::write(ws.join("tracked"), "two\n").unwrap();
    git(&ws, &["commit", "-qam", "unpushed"]);
    std::fs::write(ws.join("tracked"), "stashed\n").unwrap();
    git(&ws, &["stash", "push", "-qm", "kept"]);
    std::fs::write(ws.join("tracked"), "modified\n").unwrap();
    std::fs::write(ws.join("untracked"), "new\n").unwrap();

    Fixture {
        agent: Agent {
            node: Uuid::new_v4(),
            name: "one".into(),
            urls: vec![URL.into()],
        },
        data,
        ws,
        store,
    }
}

#[test]
fn a_worktree_keeps_its_work_after_the_shared_store_is_gone() {
    let f = fixture();
    std::fs::write(f.store.join("hooks/pre-commit"), "planted").unwrap();
    let before = (
        git(&f.ws, &["log", "--all", "--format=%H %s"]),
        git(&f.ws, &["status", "--porcelain"]),
        git(&f.ws, &["stash", "list"]),
    );

    privatise(&f.data, std::slice::from_ref(&f.agent)).unwrap();
    // A second run finds nothing left to move.
    privatise(&f.data, std::slice::from_ref(&f.agent)).unwrap();
    std::fs::remove_dir_all(&f.store).unwrap();

    let after = (
        git(&f.ws, &["log", "--all", "--format=%H %s"]),
        git(&f.ws, &["status", "--porcelain"]),
        git(&f.ws, &["stash", "list"]),
    );
    assert_eq!(after, before);
    let private = f
        .data
        .join("repos")
        .join(f.agent.node.to_string())
        .join(f.store.file_name().unwrap());
    assert!(!private.join("hooks").exists());
    assert_eq!(git(&f.ws, &["remote", "get-url", "origin"]).trim_end(), URL);
}

/// A run killed after the rename, before or after the repoint, is finished by the next one.
#[test]
fn a_run_killed_after_the_rename_completes_on_retry() {
    let f = fixture();
    let agents = std::slice::from_ref(&f.agent);
    let shared = std::fs::read_to_string(f.ws.join(".git")).unwrap();
    let log = git(&f.ws, &["log", "--all", "--format=%H %s"]);
    privatise(&f.data, agents).unwrap();
    let private = std::fs::read_to_string(f.ws.join(".git")).unwrap();

    std::fs::write(f.ws.join(".git"), &shared).unwrap();
    check(&f.data, agents).unwrap();
    for _ in 0..2 {
        let made = privatise(&f.data, agents).unwrap();
        assert!(made.contains(&f.agent.node), "it would be left unclaimed");
        assert_eq!(std::fs::read_to_string(f.ws.join(".git")).unwrap(), private);
    }
    assert_eq!(git(&f.ws, &["log", "--all", "--format=%H %s"]), log);
}

/// Only the directory the journal names is taken back, and not through a link.
#[test]
fn a_directory_in_place_of_the_journaled_one_is_refused() {
    let f = fixture();
    let agents = std::slice::from_ref(&f.agent);
    let shared = std::fs::read_to_string(f.ws.join(".git")).unwrap();
    privatise(&f.data, agents).unwrap();
    std::fs::write(f.ws.join(".git"), &shared).unwrap();
    let node = f.data.join("repos").join(f.agent.node.to_string());
    let moved = f.data.join("moved");
    std::fs::rename(&node, &moved).unwrap();

    let refused = || {
        let why = privatise(&f.data, agents).unwrap_err().to_string();
        assert!(why.contains("is already there"), "{why}");
        assert_eq!(std::fs::read_to_string(f.ws.join(".git")).unwrap(), shared);
    };
    std::os::unix::fs::symlink(&moved, &node).unwrap();
    refused();
    std::fs::remove_file(&node).unwrap();
    std::fs::create_dir(&node).unwrap();
    refused();
}

#[test]
fn a_store_that_cannot_be_copied_whole_repoints_nothing() {
    let f = fixture();
    std::os::unix::fs::symlink("/etc/passwd", f.store.join("refs/planted")).unwrap();
    let pointer = std::fs::read_to_string(f.ws.join(".git")).unwrap();

    let agents = std::slice::from_ref(&f.agent);
    for refused in [check(&f.data, agents), privatise(&f.data, agents).map(drop)] {
        let why = format!("{:#}", refused.unwrap_err());
        assert!(why.contains("migration_workspace_failed"), "{why}");
        assert!(why.contains("refs/planted"), "{why}");
    }
    assert_eq!(std::fs::read_to_string(f.ws.join(".git")).unwrap(), pointer);
    let node = f.data.join("repos").join(f.agent.node.to_string());
    assert!(!node.exists(), "a refused migration left a copy behind");
    assert!(!f.data.join("engine-tmp/repos-staging").exists());
}

#[test]
fn a_leftover_staging_dir_is_removed_without_following_its_links() {
    let f = fixture();
    let staging = f.data.join("engine-tmp/repos-staging");
    let outside = f.data.join("outside");
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("kept"), "x").unwrap();
    std::os::unix::fs::symlink(&outside, staging.join("link")).unwrap();

    privatise(&f.data, std::slice::from_ref(&f.agent)).unwrap();

    assert!(!staging.exists());
    assert!(outside.join("kept").exists());
}

#[test]
fn a_check_passes_a_sound_store_and_writes_nothing() {
    let f = fixture();
    let pointer = std::fs::read_to_string(f.ws.join(".git")).unwrap();
    check(&f.data, std::slice::from_ref(&f.agent)).unwrap();
    assert_eq!(std::fs::read_to_string(f.ws.join(".git")).unwrap(), pointer);
    assert!(!f.data.join("repos").join(f.agent.node.to_string()).exists());
    assert!(!f.data.join("engine-tmp").exists());
}

#[test]
fn a_remote_carrying_a_credential_is_never_written_to_a_config() {
    assert!(config("https://token@example.invalid/r.git").is_err());
    assert!(config("https://example.invalid/r.git\n[core]").is_err());
    assert!(config(URL).is_ok());
}

/// Adversary M1, M2: nothing that steers git or borrows objects survives.
#[test]
fn neither_worktree_config_nor_alternates_survive() {
    let f = fixture();
    let entry = std::fs::read_dir(f.store.join("worktrees"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let left_behind = [
        entry.join("config.worktree"),
        f.store.join("objects/info/alternates"),
        f.store.join("objects/info/http-alternates"),
        f.store.join("objects/info/commit-graph"),
        f.store.join("objects/pack/multi-pack-index"),
    ];
    for path in &left_behind {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "planted").unwrap();
    }

    privatise(&f.data, std::slice::from_ref(&f.agent)).unwrap();

    let private = f
        .data
        .join("repos")
        .join(f.agent.node.to_string())
        .join(f.store.file_name().unwrap());
    for path in &left_behind {
        let rel = path.strip_prefix(&f.store).unwrap();
        assert!(!private.join(rel).exists(), "{rel:?}");
    }
}

/// Adversary M3, M6: each of these fails the migration and leaves the workspace alone.
#[test]
fn a_link_a_fifo_a_bad_ref_or_a_git_directory_is_refused() {
    let refused = |f: &Fixture, what: &str| {
        let why = privatise(&f.data, std::slice::from_ref(&f.agent)).unwrap_err();
        assert!(
            why.to_string().contains("migration_workspace_failed"),
            "{what}: {why:#}"
        );
        assert!(
            !f.data.join("repos").join(f.agent.node.to_string()).exists(),
            "{what}"
        );
    };

    let f = fixture();
    std::fs::create_dir_all(f.store.join("objects/ab")).unwrap();
    let object = f.store.join("objects/ab").join("c".repeat(38));
    std::os::unix::fs::symlink("/etc/passwd", object).unwrap();
    refused(&f, "a symlinked object");

    let f = fixture();
    let fifo = f.store.join("objects/pack/planted.pack");
    std::fs::create_dir_all(fifo.parent().unwrap()).unwrap();
    assert!(Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap()
        .success());
    refused(&f, "a fifo");

    let f = fixture();
    std::fs::write(
        f.store.join("refs/heads/-x"),
        format!("{}\n", "a".repeat(40)),
    )
    .unwrap();
    refused(&f, "a bad ref name");

    let f = fixture();
    std::fs::remove_file(f.ws.join(".git")).unwrap();
    std::fs::create_dir(f.ws.join(".git")).unwrap();
    refused(&f, "a .git directory");
}

#[test]
fn a_copy_stops_at_its_caps() {
    let f = fixture();
    let objects = f.store.join("objects");
    for mut budget in [
        Budget {
            bytes: 1,
            files: 1000,
            inflated: 1 << 30,
        },
        Budget {
            bytes: 1 << 30,
            files: 0,
            inflated: 1 << 30,
        },
    ] {
        let open = open_one(&objects).unwrap();
        let copied = copy(
            &open,
            &objects,
            None,
            Tree::Objects,
            Path::new(""),
            &mut budget,
        );
        assert!(copied.is_err());
    }
}

/// The first loose object of the fixture's store, by path.
fn loose_object(f: &Fixture) -> PathBuf {
    let objects = f.store.join("objects");
    std::fs::read_dir(&objects)
        .unwrap()
        .map(|dir| dir.unwrap().path())
        .filter(|dir| dir.file_name().unwrap().len() == 2)
        .find_map(|dir| std::fs::read_dir(dir).unwrap().next())
        .expect("a local clone keeps loose objects")
        .unwrap()
        .path()
}

#[test]
fn a_loose_object_that_is_not_what_its_name_says_is_refused() {
    let refused = |f: &Fixture, what: &str| {
        let agents = std::slice::from_ref(&f.agent);
        for outcome in [check(&f.data, agents), privatise(&f.data, agents).map(drop)] {
            let why = format!("{:#}", outcome.expect_err(what));
            assert!(why.contains("migration_workspace_failed"), "{what}: {why}");
        }
        let node = f.data.join("repos").join(f.agent.node.to_string());
        assert!(!node.exists(), "{what}");
    };
    // git writes objects read-only.
    let write = |path: &Path, bytes: &[u8]| {
        let _ = std::fs::remove_file(path);
        std::fs::write(path, bytes).unwrap();
    };

    let f = fixture();
    let object = loose_object(&f);
    let sound = std::fs::read(&object).unwrap();
    let elsewhere = f.store.join("objects/ab");
    std::fs::create_dir_all(&elsewhere).unwrap();
    write(&elsewhere.join("c".repeat(38)), &sound);
    refused(&f, "another object's bytes");

    let f = fixture();
    let object = loose_object(&f);
    let mut longer = std::fs::read(&object).unwrap();
    longer.push(0);
    write(&object, &longer);
    refused(&f, "bytes after the stream");

    let f = fixture();
    write(&loose_object(&f), b"not zlib");
    refused(&f, "no stream");

    let f = fixture();
    let sha256 = f.store.join("objects/ab");
    std::fs::create_dir_all(&sha256).unwrap();
    write(&sha256.join("c".repeat(62)), &sound);
    refused(&f, "a sha-256 object");
}

#[test]
fn ref_names_follow_gits_rules() {
    for name in ["refs/heads/main", "refs/stash", "refs/remotes/origin/a-b"] {
        assert!(ref_name_ok(name), "{name}");
    }
    for name in [
        "HEAD",
        "refs/heads/-x",
        "refs/heads/a..b",
        "refs/heads/.a",
        "refs/heads/a.lock",
        "refs/heads/a b",
        "refs//a",
        "refs/heads/a@{1}",
    ] {
        assert!(!ref_name_ok(name), "{name}");
    }
    assert!(ref_content_ok("ref: refs/heads/main\n"));
    assert!(!ref_content_ok("ref: ../../wheel.db\n"));
}

#[test]
fn a_worktree_caught_mid_operation_is_listed_and_still_migrates() {
    let f = fixture();
    let agents = std::slice::from_ref(&f.agent);
    assert!(unfinished(&f.data, agents).unwrap().is_empty());
    let own = std::fs::read_to_string(f.ws.join(".git")).unwrap();
    let own = PathBuf::from(own.trim_end().strip_prefix("gitdir: ").unwrap());
    std::fs::write(own.join("MERGE_HEAD"), "0".repeat(40)).unwrap();
    std::fs::create_dir(own.join("rebase-merge")).unwrap();

    let lines = unfinished(&f.data, agents).unwrap();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[0].starts_with("WARNING: ") && lines[0].contains("mid-merge"));
    assert!(lines[1].contains(&f.agent.name) && lines[1].contains("mid-rebase"));
    check(&f.data, agents).unwrap();
    privatise(&f.data, agents).unwrap();
}

#[test]
fn a_store_already_in_a_nodes_place_is_never_adopted() {
    let f = fixture();
    let agents = std::slice::from_ref(&f.agent);
    let planted = f.data.join("repos").join(f.agent.node.to_string());
    std::fs::create_dir(&planted).unwrap();
    let pointer = std::fs::read_to_string(f.ws.join(".git")).unwrap();

    for refused in [check(&f.data, agents), privatise(&f.data, agents).map(drop)] {
        let why = format!("{:#}", refused.unwrap_err());
        assert!(why.contains("adopts nothing"), "{why}");
    }
    assert_eq!(std::fs::read_to_string(f.ws.join(".git")).unwrap(), pointer);
    assert_eq!(std::fs::read_dir(&planted).unwrap().count(), 0);
    assert!(!f.data.join("engine-tmp/repos-staging").exists());
}

#[test]
fn a_directory_swapped_for_a_link_is_not_walked_through() {
    let f = fixture();
    let agents = std::slice::from_ref(&f.agent);
    let (logs, elsewhere) = (f.store.join("logs"), f.data.join("elsewhere"));
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::rename(&logs, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &logs).unwrap();
    let why = format!("{:#}", check(&f.data, agents).unwrap_err());
    assert!(why.contains("logs is not a plain"), "{why}");
}
