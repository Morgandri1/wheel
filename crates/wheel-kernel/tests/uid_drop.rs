//! The drop `child_command` adds once a uid block is set. Its own test binary,
//! because the block is process-wide and set once.

use std::io::ErrorKind;

use wheel_kernel::spawn::{
    child_command, isolation, run_children_in, signal_child, Isolation, NodeUid, UidBlock,
};

/// Both halves in one test: the first needs the block not yet set.
///
/// With `CAP_SETUID`/`CAP_SETGID` (root) the children really drop, and the
/// test checks who they are. Without, the drop itself is refused, which still
/// shows that nothing is spawned or signalled as the engine.
#[tokio::test]
async fn once_set_every_child_and_signal_drops_first() {
    assert_eq!(isolation(), Isolation::SharedUid);
    let shared = NodeUid::for_slot(u32::MAX).unwrap();
    assert_eq!(shared.uid(), None);
    let plain = child_command("true", shared).status().await.unwrap();
    assert!(plain.success());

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
    assert!(NodeUid::for_slot(62).is_err());
    let stale = child_command("true", shared).status().await;
    assert_eq!(stale.unwrap_err().kind(), ErrorKind::PermissionDenied);

    let mut sleeper = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let pid = sleeper.id() as libc::pid_t;
    let signalled = signal_child(pid, libc::SIGKILL, node);
    for everyone in [0, -1] {
        assert!(signal_child(everyone, libc::SIGKILL, node).is_err());
    }

    let child = child_command("cat", node)
        .arg("/proc/self/status")
        .output()
        .await;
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
        Err(refused) => assert_eq!(refused.kind(), ErrorKind::PermissionDenied),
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
