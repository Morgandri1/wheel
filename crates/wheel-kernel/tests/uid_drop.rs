//! The drop `child_command` adds once a uid block is set. Its own test binary,
//! because the block is process-wide and set once.

use std::io::ErrorKind;
use std::os::unix::process::CommandExt;

use std::path::Path;

use wheel_kernel::as_node::signal_group;
use wheel_kernel::spawn::{
    child_command, isolation, run_children_in, Isolation, NodeUid, SystemUid, UidBlock,
    TMPDIR_REQUIRED,
};

/// A refused drop is only acceptable where there was no privilege to drop with.
/// As root, or where CI promises root, it means the drop itself is broken.
fn accept_refusal(refused: std::io::Error) {
    // SAFETY: cannot fail.
    let root = unsafe { libc::geteuid() } == 0;
    assert!(
        !root && std::env::var_os("WHEEL_CI_HAS_ROOT").is_none(),
        "root, but the drop was refused: {refused}"
    );
    assert_eq!(refused.kind(), ErrorKind::PermissionDenied);
}

/// Both halves in one test: the first needs the block not yet set.
///
/// With `CAP_SETUID`/`CAP_SETGID` (root) the children really drop, and the
/// test checks who they are. Without, the drop itself is refused, which still
/// shows that nothing is spawned or signalled as the engine.
#[tokio::test]
async fn once_set_every_child_and_signal_drops_first() {
    std::env::set_var("TMPDIR", "/engine-only-tmp");
    let tmpdir = |cmd: &tokio::process::Command| {
        cmd.as_std()
            .get_envs()
            .find(|(key, _)| *key == "TMPDIR")
            .and_then(|(_, value)| value.map(|v| v.to_owned()))
    };
    assert_eq!(isolation(), Isolation::SharedUid);
    let shared = NodeUid::for_slot(u32::MAX).unwrap();
    assert_eq!(shared.uid(), None);
    let mut plain = child_command("true", shared, Path::new("/"));
    assert_eq!(tmpdir(&plain), Some("/engine-only-tmp".into()));
    assert!(plain.status().await.unwrap().success());

    // SAFETY: cannot fail.
    let base = match unsafe { libc::geteuid() } {
        0 => 20000,
        uid => uid,
    };
    let block = UidBlock::new(base, 64).unwrap();
    run_children_in(block).unwrap();
    run_children_in(block).unwrap();
    assert!(run_children_in(UidBlock::new(base, 32).unwrap()).is_err());
    assert_eq!(isolation(), Isolation::EngineSplit);

    let node = NodeUid::for_slot(0).unwrap();
    assert_eq!(node.uid(), Some(base + 2));
    assert_ne!(NodeUid::for_slot(1).unwrap(), node);
    assert_eq!(NodeUid::for_slot(58).unwrap().uid(), Some(base + 60));
    assert!(NodeUid::for_slot(59).is_err());
    let system = [
        SystemUid::Fetch,
        SystemUid::VaultCredential,
        SystemUid::Builder,
    ];
    assert_eq!(
        system.map(|s| NodeUid::system(s).uid().unwrap() - base),
        [61, 62, 63]
    );
    assert!(node.in_workspaces([59]).is_err());
    let unmade = std::fs::create_dir_all(TMPDIR_REQUIRED).unwrap_err();
    assert_eq!(unmade.kind(), ErrorKind::NotADirectory);
    for run_as in [node, NodeUid::system(SystemUid::Builder)] {
        let mut split = child_command("true", run_as, Path::new("/"));
        assert_eq!(tmpdir(&split), Some(TMPDIR_REQUIRED.into()));
        split.env("TMPDIR", "/its-own");
        assert_eq!(tmpdir(&split), Some("/its-own".into()));
    }
    let stale = child_command("true", shared, Path::new("/")).status().await;
    assert_eq!(stale.unwrap_err().kind(), ErrorKind::PermissionDenied);

    let mut sleeper = std::process::Command::new("sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    let pgid = sleeper.id() as libc::pid_t;
    let signalled = signal_group(node, pgid, libc::SIGKILL).await;
    for everyone in [-pgid, 0, 1] {
        let refused = signal_group(node, everyone, libc::SIGKILL).await;
        assert_eq!(refused.unwrap_err().raw_os_error(), Some(libc::EINVAL));
    }

    let mut cat = child_command("cat", node, Path::new("/"));
    // SAFETY: runs after the drop, and `setuid` is async-signal-safe.
    unsafe {
        cat.pre_exec(move || {
            // The engine's, a sibling node's, and one outside the block.
            for other in [base, base + 3, base + 64] {
                if libc::setuid(other) == 0 {
                    return Err(std::io::Error::from_raw_os_error(libc::EEXIST));
                }
            }
            Ok(())
        });
    }
    let child = cat.arg("/proc/self/status").output().await;
    match child {
        Ok(out) => {
            let status = String::from_utf8(out.stdout).unwrap();
            let field = |name: &str| -> Vec<String> {
                let line = status.lines().find(|l| l.starts_with(name)).unwrap();
                line.split_whitespace()
                    .skip(1)
                    .map(str::to_string)
                    .collect()
            };
            let gid = block.agent_gid().to_string();
            assert_eq!(field("Uid:"), vec![(base + 2).to_string(); 4]);
            assert_eq!(field("Gid:"), vec![gid.clone(); 4]);
            assert_eq!(field("Groups:"), [gid]);
            assert_eq!(field("Umask:"), ["0007"]);
            for caps in ["CapInh:", "CapPrm:", "CapEff:", "CapAmb:"] {
                assert_eq!(field(caps), ["0000000000000000"], "{caps}");
            }
        }
        Err(refused) => accept_refusal(refused),
    }
    let system = child_command("cat", NodeUid::system(SystemUid::Fetch), Path::new("/"))
        .arg("/proc/self/status")
        .output()
        .await;
    match system {
        Ok(out) => {
            let status = String::from_utf8(out.stdout).unwrap();
            let line = |name: &str| status.lines().find(|l| l.starts_with(name)).unwrap();
            let own = (base + 61).to_string();
            for ids in ["Uid:", "Gid:"] {
                let held: Vec<&str> = line(ids).split_whitespace().skip(1).collect();
                assert_eq!(held, [own.as_str(); 4], "{ids}");
            }
            assert_eq!(line("Groups:").split_whitespace().count(), 1);
        }
        Err(refused) => accept_refusal(refused),
    }
    // The sleeper runs as this user, not the node: out of the node's reach
    // unless the engine is the one signalling.
    assert_eq!(signalled.unwrap_err().kind(), ErrorKind::PermissionDenied);
    assert!(
        sleeper.try_wait().unwrap().is_none(),
        "the engine signalled it"
    );
    sleeper.kill().unwrap();
    sleeper.wait().unwrap();
}
