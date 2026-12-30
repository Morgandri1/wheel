//! Reading the workspace's sources, for the gates that hold a rule the compiler
//! cannot.

use std::path::{Path, PathBuf};

pub fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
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
pub fn production(text: &str) -> Vec<&str> {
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
