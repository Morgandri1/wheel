//! A child running as a node cannot be handled the usual way: std enters
//! `current_dir` before the uid drop, and `kill_on_drop` signals as the engine,
//! which is refused. Neither fails in a single-uid test, so this reads the
//! sources instead.

mod sources;

use std::path::Path;

use sources::{production, rust_files};

/// Code whose children are not a node's: the host and the self-updater.
const NOT_NODE_CHILDREN: [&str; 2] = ["wheel-engine/src/host/", "wheeld/src/update/"];

/// Line numbers and text of every direct use in production code.
fn offences(text: &str) -> Vec<(usize, &str)> {
    production(text)
        .into_iter()
        .enumerate()
        .filter(|(_, line)| {
            let code = line.split("//").next().unwrap_or_default();
            code.contains(".current_dir(") || code.contains(".kill_on_drop(true)")
        })
        .map(|(n, line)| (n + 1, line.trim()))
        .collect()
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
        for (n, line) in offences(&text) {
            offenders.push(format!("{shown}:{n}: {line}"));
        }
    }
    assert!(
        offenders.is_empty(),
        "pass the cwd to spawn::child_command, and use as_node::KillGuard:\n{}",
        offenders.join("\n")
    );
}

#[test]
fn a_test_only_item_does_not_hide_the_production_code_after_it() {
    let source = r#"
#[cfg(test)]
fn fixture() {}

fn spawns() {
    cmd.current_dir(dir);
}

#[cfg(test)]
use std::fs;

impl Agent {
    #[cfg(test)]
    pub(crate) mod inline {
        fn t() {
            cmd.current_dir(dir);
        }
    }

    fn also_spawns() {
        cmd.kill_on_drop(true);
    }
}

#[cfg(test)]
mod elsewhere;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    fn t() {
        cmd.kill_on_drop(true);
    }
}

fn last() {
    cmd.current_dir(dir);
}
"#;
    let found: Vec<_> = offences(source).into_iter().map(|(n, _)| n).collect();
    assert_eq!(found, [6, 21, 37]);
}
