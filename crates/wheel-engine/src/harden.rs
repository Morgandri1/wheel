// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! What the engine does to its own process before anything else runs.

/// Closes this process to same-uid peers, which every child of the engine is.
///
/// Non-dumpable, `/proc/<engine>/environ`, `fd` and `mem` are refused to them. `environ` is the
/// exec-time environment, so it still holds the engine secret and vault key after they are removed
/// from the live one. It has to happen here rather than in the host's `pre_exec`, because `execve`
/// makes a process dumpable again.
///
/// Call before any thread or child exists. Children inherit the core limit.
#[cfg(target_os = "linux")]
pub fn harden_process() -> Result<(), String> {
    let no_core = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: both calls take plain values or a pointer to a live local, and touch only this
    // process's own attributes.
    unsafe {
        if libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) != 0 {
            return Err(last_error("PR_SET_DUMPABLE"));
        }
        if libc::setrlimit(libc::RLIMIT_CORE, &no_core) != 0 {
            return Err(last_error("RLIMIT_CORE"));
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn last_error(what: &str) -> String {
    format!("cannot set {what}: {}", std::io::Error::last_os_error())
}

/// Nothing to do: dumpability and `/proc` are Linux, and sandboxed engines only run there. Other
/// targets exist so a developer's machine can build the workspace.
#[cfg(not(target_os = "linux"))]
pub fn harden_process() -> Result<(), String> {
    Ok(())
}
