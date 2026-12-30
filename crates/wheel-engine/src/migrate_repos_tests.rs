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

#[test]
fn a_store_that_cannot_be_copied_whole_repoints_nothing() {
    let f = fixture();
    std::os::unix::fs::symlink("/etc/passwd", f.store.join("refs/planted")).unwrap();
    let pointer = std::fs::read_to_string(f.ws.join(".git")).unwrap();

    let agents = std::slice::from_ref(&f.agent);
    for refused in [check(&f.data, agents), privatise(&f.data, agents)] {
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
