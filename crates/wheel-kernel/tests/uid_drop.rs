//! The drop `child_command` adds once an agent identity is set. Its own test
//! binary, because the identity is process-wide and set once.

use std::io::ErrorKind;

use wheel_kernel::spawn::{
    child_command, isolation, run_children_as, signal_child, AgentIdentity, Isolation,
};

/// Both halves in one test: the first needs the identity not yet set.
///
/// With `CAP_SETUID`/`CAP_SETGID` (root) the children really drop, and the
/// test checks who they are. Without, the drop itself is refused, which still
/// shows that nothing is spawned or signalled as the engine.
#[tokio::test]
async fn once_set_every_child_and_signal_drops_first() {
    assert_eq!(isolation(), Isolation::SharedUid);
    let plain = child_command("true").status().await.unwrap();
    assert!(plain.success());

    // SAFETY: cannot fail.
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let agent = AgentIdentity {
        uid: uid + 1,
        gid: gid + 1,
    };
    run_children_as(agent).unwrap();
    run_children_as(agent).unwrap();
    assert!(run_children_as(AgentIdentity { uid, gid }).is_err());
    assert_eq!(isolation(), Isolation::EngineSplit);

    let mut sleeper = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let signalled = signal_child(sleeper.id() as libc::pid_t, libc::SIGKILL);
    for everyone in [0, -1] {
        assert!(signal_child(everyone, libc::SIGKILL).is_err());
    }

    match child_command("cat").arg("/proc/self/status").output().await {
        Ok(out) => {
            let status = String::from_utf8(out.stdout).unwrap();
            let field = |name: &str| -> Vec<String> {
                let line = status.lines().find(|l| l.starts_with(name)).unwrap();
                line.split_whitespace()
                    .skip(1)
                    .map(str::to_string)
                    .collect()
            };
            assert_eq!(field("Uid:"), vec![agent.uid.to_string(); 4]);
            assert_eq!(field("Gid:"), vec![agent.gid.to_string(); 4]);
            assert!(field("Groups:").is_empty());
            for caps in ["CapInh:", "CapPrm:", "CapEff:", "CapAmb:"] {
                assert_eq!(field(caps), ["0000000000000000"], "{caps}");
            }
            // The sleeper runs as this user, not the agent: out of its reach
            // unless the engine is the one signalling.
            assert_eq!(signalled.unwrap_err().kind(), ErrorKind::PermissionDenied);
        }
        Err(refused) => {
            assert_eq!(refused.kind(), ErrorKind::PermissionDenied);
            assert_eq!(signalled.unwrap_err().kind(), ErrorKind::PermissionDenied);
        }
    }
    assert!(
        sleeper.try_wait().unwrap().is_none(),
        "the engine signalled it"
    );
    sleeper.kill().unwrap();
    sleeper.wait().unwrap();
}
