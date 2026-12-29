// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The attack as an agent would make it: a same-uid child reading its parent through `/proc`.
//!
//! One test, in a binary of its own, because hardening is process-wide and cannot be undone.

#![cfg(target_os = "linux")]

use std::process::Command;

/// Runs a shell child that reads `/proc/$PPID/<what>`, returning whether it could and its stderr.
fn child_reads(command: &str, what: &str) -> (bool, String) {
    let out = Command::new("sh")
        .arg("-c")
        .arg(format!("{command} /proc/$PPID/{what} >/dev/null"))
        .env("LC_ALL", "C")
        .output()
        .expect("spawning sh");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn a_child_cannot_read_its_hardened_parents_environment_or_descriptors() {
    // SAFETY: geteuid takes no arguments and cannot fail.
    assert_ne!(unsafe { libc::geteuid() }, 0, "run this test as non-root");

    let reads = [
        ("cat", "environ"),
        ("ls", "fd/"),
        ("readlink -v", "fd/0"),
        ("readlink -v", "fd/1"),
        ("readlink -v", "fd/2"),
    ];

    for (command, what) in reads {
        let (read, stderr) = child_reads(command, what);
        assert!(read, "control: {what} should be readable first: {stderr}");
    }

    wheel_engine::harden_process().unwrap();

    for (command, what) in reads {
        let (read, stderr) = child_reads(command, what);
        assert!(!read, "a child read its parent's {what}");
        assert!(
            stderr.contains("Permission denied"),
            "{what} failed for another reason: {stderr}"
        );
    }
}
