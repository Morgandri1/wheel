//! `as_node` through the real helper process. This binary's `main` hands
//! `__as-node` to `serve`, as the engine's must.
//!
//! Unprivileged, the helper runs as this user; the paths, the protocol and the
//! error mapping are the same as under a split.

use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use wheel_kernel::as_node::{self, KillGuard, Kind};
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
    let missing = as_node::read(node, &token).await.unwrap_err();
    assert_eq!(missing.kind(), ErrorKind::NotFound, "{how}");
    let content = vec![7u8; 300 * 1024];
    as_node::write(node, &token, 0o640, &content)
        .await
        .expect(how);
    assert_eq!(as_node::read(node, &token).await.unwrap(), content, "{how}");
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
    let followed = as_node::read(node, &link).await.unwrap_err();
    assert_ne!(followed.kind(), ErrorKind::NotFound, "{how}: {followed}");
    assert_eq!(
        as_node::stat(node, &link).await.unwrap().kind,
        Kind::Symlink
    );
    let parent = root.join("alias");
    std::os::unix::fs::symlink(&home, &parent).unwrap();
    let through = as_node::read(node, &parent.join("token"))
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
        let denied = as_node::read(node, &token).await.unwrap_err();
        assert_eq!(denied.kind(), ErrorKind::PermissionDenied, "{how}");
    }

    for bad in ["relative", "/tmp/../etc/passwd", "/"] {
        let refused = as_node::read(node, bad.as_ref()).await.unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::InvalidInput, "{how}: {bad}");
    }
    let not_a_file = as_node::read(node, &home).await.unwrap_err();
    assert_eq!(not_a_file.kind(), ErrorKind::InvalidInput, "{how}");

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

    let nowhere = child_command("true", node, &root.join("nowhere"))
        .status()
        .await;
    assert_eq!(nowhere.unwrap_err().kind(), ErrorKind::NotFound);
    std::fs::remove_dir_all(root).ok();
}
