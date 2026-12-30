// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Gives each node a private copy of the git store its worktrees lived in, before the host takes
//! the shared one away: the node's branches, stashes and index are only there.
//!
//! No git is run, because the old store's config and hooks were agent-writable and the engine uid
//! holds the database. Only plain files are copied, no link is followed, and the store's config,
//! hooks, `info/` and alternates stay behind. Nothing else is running, so nothing changes under
//! the walk.

use std::ffi::OsStr;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};
use uuid::Uuid;
use wheel_std_extensions::supervisor::workspace::store_dir;

pub struct Agent {
    pub node: Uuid,
    pub name: String,
    /// The remotes its workspaces name.
    pub urls: Vec<String>,
}

struct Worktree {
    /// The name of the node whose workspace this is.
    agent: String,
    store: PathBuf,
    private: PathBuf,
    /// The entry's name under `worktrees/`.
    entry: std::ffi::OsString,
    /// The `.git` file in the workspace that points at the store.
    pointer: PathBuf,
    url: String,
}

/// Longest pointer file worth reading.
const POINTER_MAX: u64 = 8192;
/// No git store nests this deep; a tree that does is not walked to the end of the stack.
const DEPTH_MAX: usize = 64;

/// What one node's copy may still take up.
struct Budget {
    bytes: u64,
    files: u64,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            bytes: 4 << 30,
            files: 200_000,
        }
    }
}

/// Which names in a tree are part of a git store.
#[derive(Clone, Copy, PartialEq)]
enum Tree {
    /// Loose objects and packs. Alternates, commit graphs and the like stay behind.
    Objects,
    Refs,
    /// Everything.
    Plain,
}

fn hex(name: &str, len: usize) -> bool {
    name.len() == len && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether the file at `rel`, below `objects/`, is an object or a pack.
fn is_object(rel: &Path) -> bool {
    let parts: Vec<_> = rel.iter().filter_map(OsStr::to_str).collect();
    match parts.as_slice() {
        ["pack", name] => name.ends_with(".pack") || name.ends_with(".idx"),
        [dir, name] => hex(dir, 2) && hex(name, 38),
        _ => false,
    }
}

/// `git check-ref-format`, for a name under `refs/`.
fn ref_name_ok(name: &str) -> bool {
    name.starts_with("refs/")
        && !name.contains("..")
        && !name.contains("@{")
        && !name.ends_with('.')
        && !name
            .bytes()
            .any(|b| b <= b' ' || b == 0x7f || b"~^:?*[\\".contains(&b))
        && name.split('/').all(|part| {
            !part.is_empty() && !part.starts_with(['.', '-']) && !part.ends_with(".lock")
        })
}

fn oid(text: &str) -> bool {
    hex(text, 40) || hex(text, 64)
}

/// A `HEAD` or a loose ref: a commit, or the name of another ref.
fn ref_content_ok(text: &str) -> bool {
    let text = text.strip_suffix('\n').unwrap_or(text);
    match text.strip_prefix("ref: ") {
        Some(name) => ref_name_ok(name),
        None => oid(text),
    }
}

fn check_ref_file(path: &Path) -> Result<()> {
    match read_small(path)? {
        Some(text) if ref_content_ok(&text) => Ok(()),
        None if std::fs::symlink_metadata(path).is_err() => Ok(()),
        _ => bail!(
            "{} does not hold a commit or a ref under refs/",
            path.display()
        ),
    }
}

fn check_packed_refs(path: &Path) -> Result<()> {
    let found = match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        other => other.with_context(|| format!("inspecting {}", path.display()))?,
    };
    // Anything else is refused by the copy.
    if !found.is_file() || found.len() > Budget::default().bytes >> 6 {
        bail!("{} is not a plain file of a sensible size", path.display());
    }
    for line in std::fs::read_to_string(path)?.lines() {
        let sound = line.starts_with('#')
            || line.strip_prefix('^').is_some_and(oid)
            || line
                .split_once(' ')
                .is_some_and(|(id, name)| oid(id) && ref_name_ok(name));
        if !sound {
            bail!("{} has a line that is not a ref: {line:?}", path.display());
        }
    }
    Ok(())
}

/// What git leaves in a worktree's own directory while an operation is unfinished. None of it is
/// copied.
const UNFINISHED: [(&str, &str); 5] = [
    ("MERGE_HEAD", "merge"),
    ("rebase-merge", "rebase"),
    ("rebase-apply", "rebase"),
    ("CHERRY_PICK_HEAD", "cherry-pick"),
    ("BISECT_LOG", "bisect"),
];

/// The worktrees an operator should finish with before the migration, one line each.
pub fn unfinished(data_dir: &Path, agents: &[Agent]) -> Result<Vec<String>> {
    let (found, _) = worktrees(data_dir, agents)?;
    let mut lines = Vec::new();
    for wt in &found {
        let own = wt.store.join("worktrees").join(&wt.entry);
        for (marker, operation) in UNFINISHED {
            if std::fs::symlink_metadata(own.join(marker)).is_ok() {
                lines.push(format!(
                    "WARNING: {}: {} is mid-{operation}, which the migration does not carry over",
                    wt.agent,
                    wt.pointer.display()
                ));
            }
        }
    }
    Ok(lines)
}

/// Every rule [`privatise`] applies, writing nothing.
pub fn check(data_dir: &Path, agents: &[Agent]) -> Result<()> {
    let (found, mut failed) = worktrees(data_dir, agents)?;
    for wt in &found {
        if let Err(e) = copy_store(wt, None) {
            failed.push(failure(wt, &e));
        }
    }
    refuse(&failed)
}

/// Either every agent's worktrees are copied and then repointed, or nothing is written: copies are
/// staged in `engine-tmp/` and renamed into place only once all of them have passed.
pub fn privatise(data_dir: &Path, agents: &[Agent]) -> Result<()> {
    let (found, mut failed) = worktrees(data_dir, agents)?;
    let repos = data_dir.join("repos");
    let staging = data_dir.join("engine-tmp").join("repos-staging");
    // Whatever an interrupted run left is not trusted.
    remove_tree_if_there(&staging)?;
    let mut staged = Vec::new();
    for wt in &found {
        let at = staging.join(wt.private.strip_prefix(&repos)?);
        if let Err(e) = copy_store(wt, Some(&at)) {
            failed.push(failure(wt, &e));
        }
        staged.push(at);
    }
    if !failed.is_empty() {
        remove_tree_if_there(&staging)?;
        return refuse(&failed);
    }
    for (wt, at) in found.iter().zip(&staged) {
        // Two worktrees of one store share a copy, so the second finds it already moved.
        if at.exists() {
            if wt.private.exists() {
                copy(
                    at,
                    Some(&wt.private),
                    Tree::Plain,
                    at,
                    &mut Budget::default(),
                )?;
                remove_tree_if_there(at)?;
            } else {
                std::fs::create_dir_all(wt.private.parent().context("a store has a parent")?)?;
                std::fs::rename(at, &wt.private)
                    .with_context(|| format!("moving into {}", wt.private.display()))?;
            }
        }
        let gitdir = wt.private.join("worktrees").join(&wt.entry);
        let next = wt.pointer.with_extension("uid-split");
        remove_if_there(&next)?;
        std::fs::write(&next, format!("gitdir: {}\n", gitdir.display()))?;
        std::fs::rename(&next, &wt.pointer)
            .with_context(|| format!("repointing {}", wt.pointer.display()))?;
    }
    remove_tree_if_there(&staging)
}

fn failure(wt: &Worktree, why: &anyhow::Error) -> String {
    let pointer = wt.pointer.display();
    format!("copying the store behind {pointer}: {why:#}")
}

/// One refusal naming everything that failed, so an operator fixes it in one pass.
fn refuse(failed: &[String]) -> Result<()> {
    if failed.is_empty() {
        return Ok(());
    }
    bail!("migration_workspace_failed: {}", failed.join("; "))
}

/// Every worktree of a shared store that an agent's workspace still points at, and why any could
/// not be taken on.
fn worktrees(data_dir: &Path, agents: &[Agent]) -> Result<(Vec<Worktree>, Vec<String>)> {
    let repos = data_dir.join("repos");
    let mut found = Vec::new();
    let mut failed = Vec::new();
    for store in dirs_in(&repos)? {
        let Some(store_name) = store.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        // A node's own store is named by its id.
        if Uuid::parse_str(store_name).is_ok() {
            continue;
        }
        for entry in dirs_in(&store.join("worktrees"))? {
            let Some(recorded) = read_small(&entry.join("gitdir"))? else {
                continue;
            };
            let pointer = PathBuf::from(recorded.trim_end());
            let Some(agent) = agents.iter().find(|a| {
                pointer
                    .parent()
                    .is_some_and(|dir| inside(dir, &data_dir.join("ws").join(&a.name)))
            }) else {
                continue;
            };
            match std::fs::symlink_metadata(&pointer) {
                // The workspace is gone.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Ok(m) if m.is_file() && m.nlink() == 1 => {}
                _ => {
                    failed.push(format!("{} is not a plain file", pointer.display()));
                    continue;
                }
            }
            // Repointed by an earlier run.
            let points_here = read_small(&pointer)?.is_some_and(|text| {
                text.trim_end()
                    .strip_prefix("gitdir: ")
                    .is_some_and(|to| Path::new(to) == entry)
            });
            if !points_here {
                continue;
            }
            let Some(url) = agent
                .urls
                .iter()
                .find(|url| store_dir(&repos, url) == store)
            else {
                failed.push(format!(
                    "{} is a worktree of {}, which no workspace of {} names",
                    pointer.display(),
                    store.display(),
                    agent.name
                ));
                continue;
            };
            found.push(Worktree {
                agent: agent.name.clone(),
                private: repos.join(agent.node.to_string()).join(store_name),
                entry: entry.file_name().unwrap_or_default().to_os_string(),
                store: store.clone(),
                url: url.clone(),
                pointer,
            });
        }
    }
    Ok((found, failed))
}

/// Whether `path` is below `root` with no `..` and no link on the way down.
fn inside(path: &Path, root: &Path) -> bool {
    let Ok(rest) = path.strip_prefix(root) else {
        return false;
    };
    if !rest.components().all(|c| matches!(c, Component::Normal(_))) {
        return false;
    }
    let mut at = root.to_path_buf();
    let not_a_link =
        |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| !m.file_type().is_symlink());
    not_a_link(&at)
        && rest.components().all(|c| {
            at.push(c);
            not_a_link(&at)
        })
}

/// The real directories directly in `dir`; none if it is not a real directory.
fn dirs_in(dir: &Path) -> Result<Vec<PathBuf>> {
    if !std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            out.push(entry.path());
        }
    }
    out.sort();
    Ok(out)
}

/// The text of a short plain file; `None` for anything else.
fn read_small(path: &Path) -> Result<Option<String>> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_file() && m.nlink() == 1 && m.len() <= POINTER_MAX => {
            Ok(Some(std::fs::read_to_string(path)?))
        }
        Ok(_) => Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("inspecting {}", path.display())),
    }
}

/// A fresh config: nothing of the old one is trusted.
fn config(url: &str) -> Result<String> {
    let authority = url.split_once("://").map(|(_, rest)| {
        rest.split(['/', '?', '#'])
            .next()
            .unwrap_or_default()
            .to_string()
    });
    if url.chars().any(|c| c.is_control() || c == '"' || c == '\\')
        || authority.is_some_and(|a| a.contains('@'))
    {
        bail!("the workspace's remote cannot be written to a config without its credentials");
    }
    Ok(format!(
        "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = true\n\
         [remote \"origin\"]\n\turl = \"{url}\"\n"
    ))
}

/// Copy what the node's store needs into `to`; with no `to`, only check that it could be.
fn copy_store(wt: &Worktree, to: Option<&Path>) -> Result<()> {
    let config = config(&wt.url)?;
    let entry = Path::new("worktrees").join(&wt.entry);
    if let Some(to) = to {
        std::fs::create_dir_all(to.join(&entry))?;
    }
    check_ref_file(&wt.store.join("HEAD"))?;
    check_ref_file(&wt.store.join(&entry).join("HEAD"))?;
    check_packed_refs(&wt.store.join("packed-refs"))?;
    let mut budget = Budget::default();
    for (part, tree) in [
        (PathBuf::from("HEAD"), Tree::Plain),
        ("packed-refs".into(), Tree::Plain),
        ("objects".into(), Tree::Objects),
        ("refs".into(), Tree::Refs),
        ("logs".into(), Tree::Plain),
        (entry.join("HEAD"), Tree::Plain),
        (entry.join("index"), Tree::Plain),
        (entry.join("logs"), Tree::Plain),
    ] {
        let into = to.map(|to| to.join(&part));
        let from = wt.store.join(&part);
        copy(&from, into.as_deref(), tree, &from, &mut budget)?;
    }
    let Some(to) = to else {
        return Ok(());
    };
    remove_if_there(&to.join("config"))?;
    std::fs::write(to.join("config"), config)?;
    std::fs::write(
        to.join(&entry).join("gitdir"),
        format!("{}\n", wt.pointer.display()),
    )?;
    std::fs::write(to.join(&entry).join("commondir"), "../..\n")?;
    Ok(())
}

/// Copy what belongs to `tree` of a plain file or a tree of them, below `root`. Absent is fine; a
/// link, a second name for a file or a special file is not, because following or dropping one
/// would copy the wrong thing or lose work.
fn copy(
    from: &Path,
    to: Option<&Path>,
    tree: Tree,
    root: &Path,
    budget: &mut Budget,
) -> Result<()> {
    let found = match std::fs::symlink_metadata(from) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        other => other.with_context(|| format!("inspecting {}", from.display()))?,
    };
    let rel = from.strip_prefix(root)?;
    if found.is_dir() {
        if rel.components().count() >= DEPTH_MAX {
            bail!("{} is nested too deeply", from.display());
        }
        if let Some(to) = to {
            std::fs::create_dir_all(to)?;
        }
        for entry in std::fs::read_dir(from)? {
            let name = entry?.file_name();
            let into = to.map(|to| to.join(&name));
            copy(&from.join(&name), into.as_deref(), tree, root, budget)?;
        }
        return Ok(());
    }
    if !found.is_file() || found.nlink() != 1 {
        bail!("{} is not a plain single-link file", from.display());
    }
    match tree {
        Tree::Objects if !is_object(rel) => return Ok(()),
        // What an interrupted git left behind.
        Tree::Refs if from.extension().is_some_and(|e| e == "lock") => return Ok(()),
        Tree::Refs => {
            let name = Path::new("refs").join(rel);
            let name = name.to_str().filter(|name| ref_name_ok(name));
            anyhow::ensure!(name.is_some(), "{} is not a ref name", from.display());
            check_ref_file(from)?;
        }
        _ => {}
    }
    budget.files = budget
        .files
        .checked_sub(1)
        .context("the store has too many files")?;
    budget.bytes = budget
        .bytes
        .checked_sub(found.len())
        .context("the store is too large")?;
    if let Some(to) = to {
        // Objects are read-only, so a copy from an earlier run cannot be written over.
        remove_if_there(to)?;
        std::fs::copy(from, to).with_context(|| format!("copying {}", from.display()))?;
    }
    Ok(())
}

fn remove_tree_if_there(path: &Path) -> Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
}

fn remove_if_there(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
#[path = "migrate_repos_tests.rs"]
mod tests;
