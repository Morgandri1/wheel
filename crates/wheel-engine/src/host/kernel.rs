// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Kernel settings the uid split depends on (finding 070 criterion 7).
//!
//! Without `fs.protected_hardlinks`, an agent can hardlink a file the engine owns (`wheel.db`, the
//! vault material) into a directory it controls, and a later chown or chmod through that link
//! lands on the engine's file. The host refuses to start projects on such a kernel.

use std::path::Path;

pub const PROTECTED_HARDLINKS: &str = "/proc/sys/fs/protected_hardlinks";

/// Why projects may not start on this kernel, or `None`. `path` is [`PROTECTED_HARDLINKS`] outside
/// tests.
pub fn start_refusal(path: &Path) -> Option<String> {
    match std::fs::read_to_string(path) {
        Ok(v) if v.trim() == "1" => None,
        Ok(v) => Some(format!(
            "protected_hardlinks_off: fs.protected_hardlinks is {}, must be 1",
            v.trim()
        )),
        Err(e) => Some(format!(
            "protected_hardlinks_unknown: cannot read {}: {e}",
            path.display()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_kernel_that_protects_hardlinks_may_start_projects() {
        let dir = std::env::temp_dir().join(format!("wheel-kernel-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("protected_hardlinks");

        std::fs::write(&file, "1\n").unwrap();
        assert_eq!(start_refusal(&file), None);
        std::fs::write(&file, "0\n").unwrap();
        assert_eq!(
            start_refusal(&file).unwrap(),
            "protected_hardlinks_off: fs.protected_hardlinks is 0, must be 1"
        );
        let missing = dir.join("missing");
        assert!(start_refusal(&missing)
            .unwrap()
            .starts_with("protected_hardlinks_unknown: cannot read"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
