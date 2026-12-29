// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Where a test binds a unix socket (BUG-044).
//!
//! `sun_path` holds 107 bytes and a NUL, and the `TMPDIR` an engine hands its
//! agents can use most of that before a file name is added.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

const MAX_SOCKET_PATH: usize = 107;

fn shorter<'a>(a: &'a Path, b: &'a Path) -> &'a Path {
    if b.as_os_str().len() < a.as_os_str().len() {
        b
    } else {
        a
    }
}

/// A socket path in a new directory of its own, short enough to bind. The
/// directory is also the place for a test's other files.
pub fn socket_path(name: &str) -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let tmpdir = std::env::temp_dir();
    let dir =
        shorter(&tmpdir, Path::new("/tmp")).join(format!("w-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sock = dir.join("e.sock");
    assert!(
        sock.as_os_str().len() <= MAX_SOCKET_PATH,
        "socket path is over {MAX_SOCKET_PATH} bytes: {}",
        sock.display()
    );
    sock
}

#[cfg(test)]
mod checks {
    use super::*;

    #[test]
    fn a_test_socket_path_fits_and_binds() {
        let sock = socket_path("fits");
        assert!(sock.as_os_str().len() <= MAX_SOCKET_PATH, "{sock:?}");
        std::os::unix::net::UnixListener::bind(&sock).unwrap();
        std::fs::remove_dir_all(sock.parent().unwrap()).ok();
    }

    #[test]
    fn a_long_tmpdir_loses_to_tmp() {
        let long = PathBuf::from("/data/projects").join("x".repeat(100));
        assert_eq!(shorter(&long, Path::new("/tmp")), Path::new("/tmp"));
        assert_eq!(shorter(Path::new("/t"), Path::new("/tmp")), Path::new("/t"));
    }
}
