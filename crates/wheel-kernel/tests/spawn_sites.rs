//! Under a uid split a child that sets no `TMPDIR` gets an unusable one, and
//! some programs then fall back to the shared `/tmp` without a word. So every
//! function that calls `child_command` is listed here with the test showing what
//! its child is given. A new caller fails until it is listed with that test, and
//! an entry with no caller left fails too.
//!
//! It matches calls by name: `child_command` taken as a function pointer and
//! called under another name goes unseen.

mod sources;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use sources::{production, rust_files};

enum Proof {
    /// `file under crates/::function` of the test that reads the child's
    /// `TMPDIR`.
    Test(&'static str),
    /// Why the child needs none.
    NoTempFiles(&'static str),
    /// No such test yet; whose it is to write. Unused while every caller has one.
    #[allow(dead_code)]
    Todo(&'static str),
}

use Proof::{NoTempFiles, Test, Todo};

/// `(file under crates/, function, proof)`.
const ALLOWED: &[(&str, &str, Proof)] = &[
    (
        "wheel-engine/src/api/script_routes.rs",
        "execute",
        Test("wheel-engine/src/api/script_routes.rs::a_scripts_tmpdir_is_its_own_runs"),
    ),
    (
        "wheel-kernel/src/as_node.rs",
        "ask_helper",
        NoTempFiles("the helper writes its temporary files beside their target"),
    ),
    (
        "wheel-kernel/src/oauth.rs",
        "begin",
        Test(
            "wheel-kernel/src/oauth.rs::login_and_renewal_children_keep_temporary_files_in_their_own_dir",
        ),
    ),
    (
        "wheel-kernel/src/oauth.rs",
        "refresh_via_cli",
        Test(
            "wheel-kernel/src/oauth.rs::login_and_renewal_children_keep_temporary_files_in_their_own_dir",
        ),
    ),
    (
        "wheel-std-extensions/src/adapters/program.rs",
        "run",
        Test(
            "wheel-std-extensions/tests/uid_split_program.rs::a_program_childs_tmpdir_is_its_run_directory_whatever_the_input_says",
        ),
    ),
    (
        "wheel-std-extensions/src/builder.rs",
        "spawn_turn",
        Test(
            "wheel-std-extensions/tests/uid_split_builder.rs::the_host_made_directory_passes_and_the_turn_runs_as_the_builder",
        ),
    ),
    (
        "wheel-std-extensions/src/supervisor/mirror.rs",
        "git",
        Test(
            "wheel-std-extensions/src/supervisor/mirror.rs::a_fetch_childs_tmpdir_is_a_private_one_in_its_run_directory",
        ),
    ),
    (
        "wheel-std-extensions/src/supervisor/mod.rs",
        "start",
        Test(
            "wheel-std-extensions/src/supervisor/mod.rs::the_child_actually_receives_the_off_volume_scratch_dirs",
        ),
    ),
    (
        "wheel-std-extensions/src/supervisor/workspace.rs",
        "git_command",
        Test(
            "wheel-std-extensions/src/supervisor/workspace.rs::a_workspace_git_childs_tmpdir_is_the_nodes_run_directory",
        ),
    ),
];

/// The name a line declares with `fn`, if it declares one.
fn declared_fn(line: &str) -> Option<&str> {
    let mut words = line.split_whitespace();
    let qualifier =
        |w: &str| w.starts_with("pub") || ["const", "async", "unsafe", "extern"].contains(&w);
    let keyword = words.find(|w| !qualifier(w) && !w.starts_with('"'))?;
    let name = (keyword == "fn").then(|| words.next())??;
    name.split(['(', '<']).next()
}

/// The function around each call, and each renaming import, which would let a
/// call go unseen.
fn callers(text: &str) -> Vec<String> {
    let lines = production(text);
    let indent = |line: &str| line.len() - line.trim_start().len();
    let mut found = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        let code = line.split("//").next().unwrap_or_default();
        if code.contains("child_command as ") {
            found.push("(renamed import)".to_string());
        }
        let called = code.match_indices("child_command(").any(|(i, _)| {
            let before = code[..i].chars().next_back();
            !before.is_some_and(|c| c.is_alphanumeric() || c == '_') && !code[..i].ends_with("fn ")
        });
        if called {
            let around = lines[..at]
                .iter()
                .rev()
                .filter(|outer| indent(outer) < indent(line))
                .find_map(|outer| declared_fn(outer));
            found.push(around.unwrap_or("(no function)").to_string());
        }
    }
    found
}

/// Files that are only compiled for tests: `#[cfg(test)] mod name;`.
fn test_only(file: &Path, text: &str) -> Vec<PathBuf> {
    let dir = file.parent().unwrap();
    let stem = file.file_stem().unwrap().to_str().unwrap();
    let below = if ["lib", "main", "mod"].contains(&stem) {
        dir.to_path_buf()
    } else {
        dir.join(stem)
    };
    let mut out = Vec::new();
    let mut lines = text.lines().map(str::trim);
    while let Some(line) = lines.next() {
        if line != "#[cfg(test)]" {
            continue;
        }
        let mut renamed = None;
        for item in lines.by_ref() {
            if let Some(path) = item.strip_prefix("#[path = \"") {
                renamed = path.strip_suffix("\"]");
            } else if !item.starts_with("#[") && !item.starts_with("//") {
                let name = item
                    .split_once("mod ")
                    .and_then(|(_, rest)| rest.strip_suffix(';'));
                match (name, renamed) {
                    (Some(_), Some(path)) => out.push(dir.join(path)),
                    (Some(name), None) => {
                        out.push(below.join(format!("{name}.rs")));
                        out.push(below.join(name).join("mod.rs"));
                    }
                    (None, _) => {}
                }
                break;
            }
        }
    }
    out
}

#[test]
fn every_child_command_caller_is_listed_with_its_tmpdir_test() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    for entry in std::fs::read_dir(crates).unwrap() {
        let src = entry.unwrap().path().join("src");
        if src.is_dir() {
            rust_files(&src, &mut files);
        }
    }
    let texts: Vec<(PathBuf, String)> = files
        .into_iter()
        .map(|f| {
            let text = std::fs::read_to_string(&f).unwrap();
            (f, text)
        })
        .collect();
    let skipped: BTreeSet<PathBuf> = texts.iter().flat_map(|(f, t)| test_only(f, t)).collect();

    let mut wrong = BTreeSet::new();
    let mut matched = BTreeSet::new();
    for (file, text) in texts.iter().filter(|(f, _)| !skipped.contains(f)) {
        let shown = file.strip_prefix(crates).unwrap().display().to_string();
        for function in callers(text) {
            let entry = ALLOWED
                .iter()
                .position(|(f, name, _)| *f == shown && *name == function);
            matched.extend(entry);
            match entry.map(|i| &ALLOWED[i]) {
                None => wrong.insert(format!("{shown}:{function}: not listed")),
                Some((_, _, Test(test))) => {
                    let (file, name) = test.split_once("::").unwrap();
                    let declared = std::fs::read_to_string(crates.join(file))
                        .is_ok_and(|t| t.lines().any(|l| declared_fn(l) == Some(name)));
                    !declared && wrong.insert(format!("{shown}:{function}: no test `{test}`"))
                }
                Some((_, _, Todo(owner))) => wrong.insert(format!(
                    "{shown}:{function}: no TMPDIR test yet, {owner} to write it"
                )),
                Some((_, _, NoTempFiles(why))) => {
                    assert!(!why.is_empty());
                    false
                }
            };
        }
    }
    for (i, (file, function, _)) in ALLOWED.iter().enumerate() {
        if !matched.contains(&i) {
            wrong.insert(format!(
                "{file}:{function}: listed, but nothing there calls it"
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "give the child a TMPDIR of its own node, test it, and list the caller here:\n{}",
        wrong.into_iter().collect::<Vec<_>>().join("\n")
    );
}

#[test]
fn calls_are_attributed_to_their_function_and_test_code_is_left_out() {
    let source = r#"
pub(crate) async fn outer<T>(x: T) {
    fn inner() {}
    let c = child_command("a", me, cwd);
}

impl S {
    pub fn method(&self) {
        let c = wheel_kernel::spawn::child_command(
            "b",
        );
        every_child_command(x); // child_command("comment")
    }
}

use spawn::child_command as start;

#[cfg(test)]
mod tests {
    fn t() {
        child_command("c", me, cwd);
    }
}
"#;
    assert_eq!(callers(source), ["outer", "method", "(renamed import)"]);

    let declared = "#[cfg(test)]\nmod a;\n#[cfg(test)]\n#[path = \"b_tests.rs\"]\nmod tests;\n";
    assert_eq!(
        test_only(Path::new("src/x.rs"), declared),
        ["src/x/a.rs", "src/x/a/mod.rs", "src/b_tests.rs"].map(PathBuf::from)
    );
}
