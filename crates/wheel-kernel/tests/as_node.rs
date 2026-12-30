//! `as_node` through the real helper process. This binary's `main` hands
//! `__as-node` to `serve`, as the engine's must.
//!
//! Unprivileged, the helper runs as this user; the paths, the protocol and the
//! error mapping are the same as under a split.

use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use wheel_kernel::as_node::{self, KillGuard, Kind, Usage};
use wheel_kernel::spawn::{child_command, NodeUid};

fn main() {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() == Some(as_node::SUBCOMMAND.as_ref()) {
        std::process::exit(as_node::serve(args));
    }
    let runtime = tokio::runtime::Runtime::new().unwrap();
    // Both ways of carrying an operation out must behave alike.
    runtime.block_on(files("in process"));
    as_node::always_use_helper();
    runtime.block_on(files("through the helper"));
    runtime.block_on(processes());
    println!("as_node: ok");
}

fn scratch() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("as-node-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    // No component may be a symlink, and TMPDIR may hold one.
    dir.canonicalize().unwrap()
}

async fn files(how: &str) {
    let node = NodeUid::for_slot(0).unwrap();
    let root = scratch();
    let outside = root.join("outside");
    std::fs::write(&outside, "not the node's").unwrap();
    let home = root.join("creds").join("n1");

    as_node::mkdir(node, &home, 0o700).await.expect(how);
    as_node::mkdir(node, &home, 0o700).await.expect(how);
    let made = as_node::stat(node, &home).await.unwrap();
    assert_eq!((made.kind, made.mode), (Kind::Dir, 0o700), "{how}");

    let token = home.join("token");
    let missing = as_node::read(node, &token, as_node::MAX_BYTES)
        .await
        .unwrap_err();
    assert_eq!(missing.kind(), ErrorKind::NotFound, "{how}");
    let content = vec![7u8; 300 * 1024];
    as_node::write(node, &token, 0o640, &content)
        .await
        .expect(how);
    assert_eq!(
        as_node::read(node, &token, as_node::MAX_BYTES)
            .await
            .unwrap(),
        content,
        "{how}"
    );
    let size = content.len() as u64;
    assert_eq!(as_node::read(node, &token, size).await.unwrap(), content);
    let over = as_node::read(node, &token, size - 1).await.unwrap_err();
    assert_eq!(over.kind(), ErrorKind::InvalidData, "{how}");
    let stat = as_node::stat(node, &token).await.unwrap();
    assert_eq!(
        (stat.kind, stat.mode, stat.len),
        (Kind::File, 0o640, content.len() as u64),
        "{how}"
    );
    assert_eq!(std::fs::read_dir(&home).unwrap().count(), 1, "no temp left");

    // A planted link is never followed: not to read, not as a parent, and a
    // write replaces it.
    let link = home.join("link");
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    let followed = as_node::read(node, &link, as_node::MAX_BYTES)
        .await
        .unwrap_err();
    assert_ne!(followed.kind(), ErrorKind::NotFound, "{how}: {followed}");
    assert_eq!(
        as_node::stat(node, &link).await.unwrap().kind,
        Kind::Symlink
    );
    let parent = root.join("alias");
    std::os::unix::fs::symlink(&home, &parent).unwrap();
    let through = as_node::read(node, &parent.join("token"), as_node::MAX_BYTES)
        .await
        .unwrap_err();
    assert_ne!(through.kind(), ErrorKind::NotFound, "{how}: {through}");
    as_node::write(node, &link, 0o600, b"mine")
        .await
        .expect(how);
    assert_eq!(as_node::stat(node, &link).await.unwrap().kind, Kind::File);
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "not the node's");

    // Unreadable is an error of its own, never "not there".
    std::fs::set_permissions(&token, PermissionsExt::from_mode(0o000)).unwrap();
    // SAFETY: cannot fail.
    if unsafe { libc::geteuid() } != 0 {
        let denied = as_node::read(node, &token, as_node::MAX_BYTES)
            .await
            .unwrap_err();
        assert_eq!(denied.kind(), ErrorKind::PermissionDenied, "{how}");
    }

    for bad in ["relative", "/tmp/../etc/passwd", "/"] {
        let refused = as_node::read(node, bad.as_ref(), as_node::MAX_BYTES)
            .await
            .unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::InvalidInput, "{how}: {bad}");
    }
    let not_a_file = as_node::read(node, &home, as_node::MAX_BYTES)
        .await
        .unwrap_err();
    assert_eq!(not_a_file.kind(), ErrorKind::InvalidInput, "{how}");

    let mut listed = as_node::list(node, &home).await.expect(how);
    listed.sort_by(|a, b| a.name.cmp(&b.name));
    let seen: Vec<_> = listed.iter().map(|e| (e.name.to_str(), e.kind)).collect();
    assert_eq!(
        seen,
        [(Some("link"), Kind::File), (Some("token"), Kind::File)],
        "{how}"
    );
    let empty = home.join("empty");
    as_node::mkdir(node, &empty, 0o700).await.expect(how);
    assert!(as_node::list(node, &empty).await.expect(how).is_empty());
    for not_a_dir in [&token, &parent, &root.join("nowhere")] {
        assert!(as_node::list(node, not_a_dir).await.is_err(), "{how}");
    }

    let log = home.join("log");
    as_node::write(node, &log, 0o600, b"one\ntwo\nthree\npart")
        .await
        .expect(how);
    // 18 bytes. The window is cut after its first newline, even when it began
    // on a line's first byte; the whole file comes back as it is.
    for (window, lines) in [
        (100, "one\ntwo\nthree\npart"),
        (18, "one\ntwo\nthree\npart"),
        (17, "two\nthree\npart"),
        (14, "three\npart"),
        (10, "part"),
        (3, ""),
    ] {
        let got = as_node::tail(node, &log, window).await.expect(how);
        assert_eq!(got, lines.as_bytes(), "{how}: last {window}");
    }

    let session = home.join("projects").join("p").join("s.jsonl");
    as_node::mkdir(node, session.parent().unwrap(), 0o700)
        .await
        .expect(how);
    as_node::write(node, &session, 0o600, b"x\n")
        .await
        .expect(how);
    std::os::unix::fs::symlink(&root, home.join("projects").join("away")).unwrap();
    let projects = home.join("projects");
    let found = as_node::find(node, &projects, "s.jsonl", 2)
        .await
        .expect(how);
    assert_eq!(found.len(), 1, "{how}");
    assert_eq!(
        (found[0].path.as_path(), found[0].size),
        (session.as_path(), 2)
    );
    assert!(as_node::find(node, &projects, "s.jsonl", 1)
        .await
        .expect(how)
        .is_empty());
    // Eight levels down is reachable, nine is not and cannot be asked for.
    let mut deep = projects.clone();
    for level in 1..=8 {
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("config"), level.to_string()).unwrap();
        deep.push("d");
    }
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::write(deep.join("config"), "9").unwrap();
    let mut levels: Vec<usize> = as_node::find(node, &projects, "config", 8)
        .await
        .expect(how)
        .iter()
        .map(|f| f.path.strip_prefix(&projects).unwrap().components().count())
        .collect();
    levels.sort_unstable();
    assert_eq!(levels, [1, 2, 3, 4, 5, 6, 7, 8], "{how}");
    for (name, depth) in [("s.jsonl", 0), ("s.jsonl", 9), ("p/s.jsonl", 2)] {
        assert!(as_node::find(node, &projects, name, depth).await.is_err());
    }

    let used = as_node::usage(node, &projects).await.expect(how);
    std::fs::write(outside.with_extension("big"), vec![1u8; 1 << 20]).unwrap();
    assert_eq!(
        as_node::usage(node, &projects).await.expect(how),
        used,
        "{how}: the link out was counted"
    );
    assert!(
        matches!(used, Usage::Bytes(n) if n > 0 && n < 1 << 20),
        "{how}: {used:?}"
    );
    assert!(as_node::usage(node, &root.join("nowhere")).await.is_err());

    std::os::unix::fs::symlink(&root, home.join("up")).unwrap();
    std::fs::create_dir(home.join("sub")).unwrap();
    std::fs::write(home.join("sub").join("f"), "x").unwrap();
    as_node::remove_tree(node, &home).await.expect(how);
    assert!(!home.exists() && outside.exists(), "{how}");
    let gone = as_node::remove_tree(node, &home).await.unwrap_err();
    assert_eq!(gone.kind(), ErrorKind::NotFound, "{how}");
    std::fs::remove_dir_all(root).ok();
}

async fn processes() {
    let node = NodeUid::for_slot(0).unwrap();
    let root = scratch();
    let sleeper = |root: &PathBuf| {
        let mut cmd = child_command("sh", node, root);
        cmd.args(["-c", "pwd; exec sleep 30"]).process_group(0);
        cmd.stdout(std::process::Stdio::piped()).spawn().unwrap()
    };

    let mut child = sleeper(&root);
    let mut line = String::new();
    {
        use tokio::io::AsyncBufReadExt;
        let out = child.stdout.take().unwrap();
        tokio::io::BufReader::new(out)
            .read_line(&mut line)
            .await
            .unwrap();
    }
    assert_eq!(line.trim(), root.to_str().unwrap(), "the cwd was applied");
    as_node::signal_group(node, child.id().unwrap() as i32, libc::SIGKILL)
        .await
        .unwrap();
    assert!(!child.wait().await.unwrap().success());

    let mut child = sleeper(&root);
    as_node::kill(&mut child, node).await.unwrap();

    let mut child = sleeper(&root);
    drop(KillGuard::group(&child, node));
    assert!(!child.wait().await.unwrap().success());

    let file = root.join("file");
    std::fs::write(&file, "").unwrap();
    let not_a_dir = child_command("true", node, &file).status().await;
    assert_eq!(not_a_dir.unwrap_err().kind(), ErrorKind::NotADirectory);
    let unsplit = as_node::signal_all(node, libc::SIGKILL).await;
    assert_eq!(unsplit.unwrap_err().kind(), ErrorKind::Unsupported);

    let leaky = std::process::Command::new(std::env::current_exe().unwrap())
        .args([as_node::SUBCOMMAND, "stat", "/tmp"])
        .env("WHEEL_VAULT_KEY", "x")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(!leaky.status.success());
    assert!(String::from_utf8_lossy(&leaky.stdout).contains("WHEEL_"));

    let nowhere = child_command("true", node, &root.join("nowhere"))
        .status()
        .await;
    assert_eq!(nowhere.unwrap_err().kind(), ErrorKind::NotFound);
    std::fs::remove_dir_all(root).ok();
}
