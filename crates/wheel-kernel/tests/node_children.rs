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

/// The source without its `#[cfg(test)] mod` blocks, those lines left blank.
///
/// A block ends at the first `}` indented like its `mod` line, which rustfmt
/// guarantees. Anything this cannot place stays in, so a mistake fails the gate
/// instead of hiding code from it.
fn production(text: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = text.lines().collect();
    let mut at = 0;
    while at < lines.len() {
        if let Some(end) = test_module_end(&lines, at) {
            lines[at..=end].fill("");
            at = end;
        }
        at += 1;
    }
    lines
}

fn test_module_end(lines: &[&str], at: usize) -> Option<usize> {
    if lines[at].trim() != "#[cfg(test)]" {
        return None;
    }
    let item = (at + 1..lines.len()).find(|&i| {
        let line = lines[i].trim_start();
        !(line.starts_with("#[") || line.starts_with("//"))
    })?;
    let mut words = lines[item].split_whitespace();
    let keyword = words.find(|w| !w.starts_with("pub"))?;
    if keyword != "mod" {
        return None;
    }
    if lines[item].ends_with(';') || lines[item].ends_with("{}") {
        return Some(item);
    }
    let indent = lines[item].len() - lines[item].trim_start().len();
    let close = format!("{}}}", &lines[item][..indent]);
    (item + 1..lines.len()).find(|&i| lines[i] == close)
}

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
