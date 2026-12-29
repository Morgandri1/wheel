//! §6 3c: every variable any crate sets on a child is reserved, read from
//! the code itself so the list cannot fall behind it.

use std::path::{Path, PathBuf};

/// Set on a child on purpose from a vault or a stored login, so a vault must
/// stay able to supply them.
const CREDENTIALS: &[&str] = &["GITHUB_TOKEN"];

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

fn is_name(s: &str) -> bool {
    s.len() > 1
        && s.starts_with(|c: char| c.is_ascii_uppercase() || c == '_')
        && s.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

fn is_test_file(path: &Path) -> bool {
    path.file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s == "tests" || s.ends_with("_tests"))
}

/// The names a source file sets: `.env("X"`, and `("X".into(), …)` pairs as the
/// harness drivers and the tool-cache table write them. Test modules excluded.
fn names_set(source: &str) -> Vec<String> {
    let code: String = source.split_whitespace().collect();
    let code = code.split("#[cfg(test)]mod").next().unwrap_or_default();
    let mut found = Vec::new();
    for marker in [".env(\"", "set_var(\"", "(\""] {
        for piece in code.split(marker).skip(1) {
            let Some((name, rest)) = piece.split_once('"') else {
                continue;
            };
            let pair = rest.starts_with(".into(),")
                || rest.starts_with(".to_string(),")
                || rest.starts_with(",\".");
            if is_name(name) && (marker != "(\"" || pair) {
                found.push(name.to_string());
            }
        }
    }
    found
}

#[test]
fn every_variable_the_code_sets_is_reserved() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&crates).unwrap() {
        sources(&entry.unwrap().path().join("src"), &mut files);
    }
    files.retain(|f| !is_test_file(f));

    let mut set: Vec<String> = files
        .iter()
        .flat_map(|f| names_set(&std::fs::read_to_string(f).unwrap()))
        .chain(
            wheel_kernel::spawn::INHERITED_ENV
                .iter()
                .map(|s| s.to_string()),
        )
        .chain([wheel_board::spawn::ENV_TOKEN_FILE.to_string()])
        .collect();
    set.sort();
    set.dedup();
    // The scan must keep finding what is known to be set, or it proves nothing.
    for known in [
        "GIT_ASKPASS",
        "CLAUDE_CONFIG_DIR",
        "HOME",
        "PNPM_HOME",
        "CARGO_TARGET_DIR",
    ] {
        assert!(
            set.iter().any(|n| n == known),
            "the scan lost {known}: {set:?}"
        );
    }

    let unreserved: Vec<&String> = set
        .iter()
        .filter(|n| !CREDENTIALS.contains(&n.as_str()))
        .filter(|n| wheel_board::reserved_env_name(n).is_none())
        .collect();
    assert!(
        unreserved.is_empty(),
        "set on a child but a vault may still supply them: {unreserved:?}"
    );
}
