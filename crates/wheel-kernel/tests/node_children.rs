//! A child running as a node cannot be handled the usual way: std enters
//! `current_dir` before the uid drop, and `kill_on_drop` signals as the engine,
//! which is refused. Neither fails in a single-uid test, so this reads the
//! sources instead.

use std::path::{Path, PathBuf};

/// Code whose children are not a node's: the host and the self-updater.
const NOT_NODE_CHILDREN: [&str; 2] = ["wheel-engine/src/host/", "wheeld/src/update/"];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn no_node_child_uses_current_dir_or_kill_on_drop() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    for name in [
        "wheel-kernel",
        "wheel-std-extensions",
        "wheel-engine",
        "wheeld",
    ] {
        rust_files(&crates.join(name).join("src"), &mut files);
    }

    let mut offenders = Vec::new();
    for file in &files {
        let shown = file.strip_prefix(crates).unwrap().display().to_string();
        if NOT_NODE_CHILDREN.iter().any(|p| shown.starts_with(p)) {
            continue;
        }
        let text = std::fs::read_to_string(file).unwrap();
        let production = text.split("#[cfg(test)]").next().unwrap_or_default();
        for (n, line) in production.lines().enumerate() {
            let code = line.split("//").next().unwrap_or_default();
            if code.contains(".current_dir(") || code.contains(".kill_on_drop(true)") {
                offenders.push(format!("{shown}:{}: {}", n + 1, line.trim()));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "pass the cwd to spawn::child_command, and use as_node::KillGuard:\n{}",
        offenders.join("\n")
    );
}
