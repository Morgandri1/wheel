// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! `wheel-host probe-uid-split` (finding 070 S0), run as the real binary.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::process::Command;

fn probe(args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_wheel-host"))
        .arg("probe-uid-split")
        .args(args)
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

fn is_root() -> bool {
    // SAFETY: no arguments, cannot fail.
    unsafe { libc::geteuid() == 0 }
}

#[test]
fn bad_arguments_fail_without_probing() {
    let (ok, out) = probe(&["--base", "x"]);
    assert!(!ok);
    assert_eq!(out.trim(), "FAIL args: bad base \"x\"");
    assert!(!probe(&["--nope"]).0);
}

#[test]
fn unprivileged_the_probe_fails_and_says_why() {
    if is_root() {
        return;
    }
    let (ok, out) = probe(&[]);
    assert!(!ok);
    assert!(out.contains("FAIL engine: not run: needs root"), "{out}");
    assert!(out.contains("protected_hardlinks"), "{out}");
}

/// Root only (QA's process job, and what Morgan runs on Railway): every check passes, and the
/// engine-side checks really ran in the dropped child.
#[test]
fn as_root_every_check_passes() {
    if !is_root() {
        assert_ne!(
            std::env::var("WHEEL_CI_HAS_ROOT").as_deref(),
            Ok("1"),
            "WHEEL_CI_HAS_ROOT=1 but this test is not running as root"
        );
        eprintln!("skipped: needs root");
        return;
    }
    let (ok, out) = probe(&["--base", "2147352000"]);
    assert!(ok, "{out}");
    for check in [
        "PASS engine launch",
        "PASS ids",
        "PASS caps",
        "PASS seccomp",
        "PASS setuid(0)",
        "PASS setuid(agent gid as uid)",
        "PASS setuid(next block)",
        "PASS setgid(slot)",
        "PASS unshare(CLONE_NEWUSER)",
        "PASS clone3",
        "PASS i386 setuid32",
        "PASS setresuid(slot)",
        "INFO userns block map (G1 option 1): ",
    ] {
        assert!(out.contains(check), "missing {check:?} in\n{out}");
    }
}
