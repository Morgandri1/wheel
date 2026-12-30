// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Gives each node a private copy of the git store its worktrees lived in, before the host takes
//! the shared one away: the node's branches, stashes and index are only there.
//!
//! No git is run, because the old store's config and hooks were agent-writable and the engine uid
//! holds the database. Only plain files are copied, and the store's config, hooks, `info/` and
//! alternates stay behind. `--check` walks a live board, so every component is opened without
//! following a link and judged on the descriptor that is then read.

use std::collections::{BTreeMap, HashSet};
use std::ffi::{CString, OsStr};
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};
use flate2::read::ZlibDecoder;
use sha1::{Digest, Sha1};
use uuid::Uuid;
use wheel_std_extensions::supervisor::workspace::store_dir;

use crate::host::migrate::rm_at;
use crate::migrate::write_private;

pub struct Agent {
    pub node: Uuid,
    pub name: String,
    /// The remotes its workspaces name.
    pub urls: Vec<String>,
}

struct Worktree {
    node: Uuid,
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
    /// What its loose objects may inflate to, so a few small files cannot hold the migration up.
    inflated: u64,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            bytes: 4 << 30,
            files: 200_000,
            inflated: 16 << 30,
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
        _ => loose_id(rel).is_some(),
    }
}

/// The id a loose object's path gives it; `None` for anything that is not a loose object.
fn loose_id(rel: &Path) -> Option<String> {
    let parts: Vec<_> = rel.iter().filter_map(OsStr::to_str).collect();
    match parts.as_slice() {
        [dir, name] if hex(dir, 2) && (hex(name, 38) || hex(name, 62)) => {
            Some(format!("{dir}{name}"))
        }
        _ => None,
    }
}

/// The file at `path` is one zlib stream and nothing after it, and what it inflates to hashes to
/// `id`. SHA-1 only: the config written for the copy cannot describe a SHA-256 repository.
fn check_loose(path: &Path, shown: &Path, id: &str, budget: &mut Budget) -> Result<()> {
    anyhow::ensure!(
        id.len() == 40,
        "{} belongs to a SHA-256 repository, which the migration cannot carry over",
        shown.display()
    );
    let file = File::open(path).with_context(|| format!("opening {}", shown.display()))?;
    let length = file.metadata()?.len();
    let mut inflating = ZlibDecoder::new(file);
    let mut hash = Sha1::new();
    let mut chunk = vec![0; 64 * 1024];
    loop {
        let read = inflating
            .read(&mut chunk)
            .with_context(|| format!("{} does not inflate", shown.display()))?;
        if read == 0 {
            break;
        }
        budget.inflated = budget
            .inflated
            .checked_sub(read as u64)
            .context("the store's objects inflate to too much")?;
        hash.update(&chunk[..read]);
    }
    let actual: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    anyhow::ensure!(
        inflating.total_in() == length && actual == id,
        "{} is not the object its name says",
        shown.display()
    );
    Ok(())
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

/// The path of an open file, or of `name` inside an open directory.
fn fd_path(open: &File) -> PathBuf {
    Path::new("/proc/self/fd").join(open.as_raw_fd().to_string())
}

fn at(open: &File, name: impl AsRef<Path>) -> PathBuf {
    fd_path(open).join(name)
}

fn open_one(path: &Path) -> std::io::Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        // Not blocking, so a fifo opens and is then refused for what it is.
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

/// `rel` below `root`, one component at a time, none of them a link; `None` if it is not there.
fn open_beneath(root: &Path, rel: &Path) -> Result<Option<File>> {
    let mut open = open_one(root).with_context(|| format!("opening {}", root.display()))?;
    for part in rel.components() {
        let Component::Normal(name) = part else {
            bail!("{} is not a path below {}", rel.display(), root.display());
        };
        open = match open_one(&at(&open, name)) {
            Ok(next) => next,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "{} is not a plain single-link file or a directory",
                        root.join(rel).display()
                    )
                })
            }
        };
    }
    Ok(Some(open))
}

fn check_ref(file: &File, shown: &Path) -> Result<()> {
    match small_text(file)? {
        Some(text) if ref_content_ok(&text) => Ok(()),
        _ => bail!(
            "{} does not hold a commit or a ref under refs/",
            shown.display()
        ),
    }
}

fn check_ref_file(store: &Path, rel: &Path) -> Result<()> {
    match open_beneath(store, rel)? {
        Some(file) => check_ref(&file, &store.join(rel)),
        None => Ok(()),
    }
}

fn check_packed_refs(store: &Path) -> Result<()> {
    let path = store.join("packed-refs");
    let Some(mut file) = open_beneath(store, Path::new("packed-refs"))? else {
        return Ok(());
    };
    let found = file.metadata()?;
    if !found.is_file() || found.len() > Budget::default().bytes >> 6 {
        bail!("{} is not a plain file of a sensible size", path.display());
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    for line in text.lines() {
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

/// The (dev, ino) of each `repos/<node>` a run of this migration renamed into place, recorded
/// before the rename so that a run killed after it can be repeated.
type Journal = BTreeMap<Uuid, (u64, u64)>;

const JOURNAL: &str = "repos-journal.json";

fn journal_path(data_dir: &Path) -> PathBuf {
    data_dir.join("engine-tmp").join(JOURNAL)
}

fn read_journal(data_dir: &Path) -> Result<Journal> {
    let path = journal_path(data_dir);
    match std::fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("reading {}", path.display()))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Journal::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// The nodes whose `repos/` directory is the very one the journal names, and not a link to it.
fn ours(data_dir: &Path, journal: &Journal) -> HashSet<Uuid> {
    journal
        .iter()
        .filter(|(node, id)| {
            std::fs::symlink_metadata(data_dir.join("repos").join(node.to_string()))
                .is_ok_and(|m| m.is_dir() && (m.dev(), m.ino()) == **id)
        })
        .map(|(node, _)| *node)
        .collect()
}

/// A node's `repos/` directory is only ever one this migration made: anything else there could
/// have been planted, and nothing is merged into it.
fn taken(data_dir: &Path, found: &[Worktree], ours: &HashSet<Uuid>) -> Vec<String> {
    let mut lines: Vec<_> = found
        .iter()
        .filter(|wt| !ours.contains(&wt.node))
        .filter_map(|wt| wt.private.parent())
        .filter(|node| std::fs::symlink_metadata(node).is_ok())
        .map(|node| {
            let shown = node.strip_prefix(data_dir).unwrap_or(node).display();
            format!("{shown} is already there, and the migration adopts nothing")
        })
        .collect();
    lines.sort();
    lines.dedup();
    lines
}

/// Every rule [`privatise`] applies, writing nothing.
pub fn check(data_dir: &Path, agents: &[Agent]) -> Result<()> {
    let (found, mut failed) = worktrees(data_dir, agents)?;
    let ours = ours(data_dir, &read_journal(data_dir)?);
    failed.extend(taken(data_dir, &found, &ours));
    for wt in &found {
        if let Err(e) = copy_store(wt, None) {
            failed.push(failure(wt, &e));
        }
    }
    refuse(&failed)
}

/// Either every agent's worktrees are copied and then repointed, or nothing is written: copies are
/// staged in `engine-tmp/` and renamed into place only once all of them have passed. Returns the
/// nodes whose `repos/` directory this migration made, in this run or an interrupted one.
pub fn privatise(data_dir: &Path, agents: &[Agent]) -> Result<HashSet<Uuid>> {
    let (found, mut failed) = worktrees(data_dir, agents)?;
    let mut journal = read_journal(data_dir)?;
    let mut ours = ours(data_dir, &journal);
    failed.extend(taken(data_dir, &found, &ours));
    let repos = data_dir.join("repos");
    let staging = data_dir.join("engine-tmp").join("repos-staging");
    // Whatever an interrupted run left is not trusted.
    remove_staging(&staging)?;
    for wt in &found {
        if ours.contains(&wt.node) {
            let gitdir = wt.private.join("worktrees").join(&wt.entry);
            if !gitdir.is_dir() {
                let why = anyhow::anyhow!("the earlier copy does not hold this worktree");
                failed.push(failure(wt, &why));
            }
            continue;
        }
        let into = staging.join(wt.private.strip_prefix(&repos)?);
        if let Err(e) = copy_store(wt, Some(&into)) {
            failed.push(failure(wt, &e));
        }
    }
    if !failed.is_empty() {
        // The refusal is what the operator needs; the next run removes what is left.
        if let Err(e) = remove_staging(&staging) {
            tracing::warn!(error = %e, "could not remove the refused copies");
        }
        return refuse(&failed).map(|()| HashSet::new());
    }
    let mut nodes: Vec<_> = found
        .iter()
        .filter(|wt| !ours.contains(&wt.node))
        .map(|wt| wt.node)
        .collect();
    nodes.sort();
    nodes.dedup();
    if !nodes.is_empty() {
        for node in &nodes {
            let made = std::fs::symlink_metadata(staging.join(node.to_string()))?;
            journal.insert(*node, (made.dev(), made.ino()));
        }
        write_private(&journal_path(data_dir), &serde_json::to_vec(&journal)?)?;
    }
    for node in nodes {
        let into = repos.join(node.to_string());
        rename_new(&staging.join(node.to_string()), &into)
            .with_context(|| format!("moving into {}", into.display()))?;
        ours.insert(node);
    }
    for wt in &found {
        let gitdir = wt.private.join("worktrees").join(&wt.entry);
        repoint(data_dir, &wt.pointer, &gitdir)
            .with_context(|| format!("repointing {}", wt.pointer.display()))?;
    }
    remove_staging(&staging)?;
    Ok(ours)
}

/// Replaces the pointer through its directory's descriptor, reached without following a link.
fn repoint(data_dir: &Path, pointer: &Path, gitdir: &Path) -> Result<()> {
    let (parent, name) = pointer
        .parent()
        .zip(pointer.file_name())
        .context("a pointer is in a directory")?;
    let dir =
        open_beneath(data_dir, parent.strip_prefix(data_dir)?)?.context("the workspace is gone")?;
    let next = at(&dir, Path::new(name).with_extension("uid-split"));
    remove_if_there(&next)?;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&next)?
        .write_all(format!("gitdir: {}\n", gitdir.display()).as_bytes())?;
    std::fs::rename(&next, at(&dir, name))?;
    Ok(())
}

/// A rename that fails rather than replace anything.
#[cfg(target_os = "linux")]
fn rename_new(from: &Path, to: &Path) -> std::io::Result<()> {
    let c = |path: &Path| std::ffi::CString::new(path.as_os_str().as_bytes());
    let (from, to) = (c(from)?, c(to)?);
    // SAFETY: both are NUL-terminated paths that outlive the call.
    let moved = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if moved == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// There is no uid split off Linux, so nothing is migrated there.
#[cfg(not(target_os = "linux"))]
fn rename_new(_: &Path, _: &Path) -> std::io::Result<()> {
    Err(ErrorKind::Unsupported.into())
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
    for store in dirs_in(data_dir, &repos)? {
        let Some(store_name) = store.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        // A node's own store is named by its id.
        if Uuid::parse_str(store_name).is_ok() {
            continue;
        }
        for entry in dirs_in(data_dir, &store.join("worktrees"))? {
            let Some(recorded) = read_small(data_dir, &entry.join("gitdir"))? else {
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
            let points_here = read_small(data_dir, &pointer)?.is_some_and(|text| {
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
                node: agent.node,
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

/// The real directories directly in `dir`, below `data_dir`; none if it is not one.
fn dirs_in(data_dir: &Path, dir: &Path) -> Result<Vec<PathBuf>> {
    let open = match open_beneath(data_dir, dir.strip_prefix(data_dir)?) {
        Ok(Some(open)) if open.metadata()?.is_dir() => open,
        _ => return Ok(Vec::new()),
    };
    let mut out = Vec::new();
    for entry in std::fs::read_dir(at(&open, ""))? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            out.push(dir.join(entry.file_name()));
        }
    }
    out.sort();
    Ok(out)
}

/// The text of a short plain file; `None` for anything else.
fn small_text(mut file: &File) -> Result<Option<String>> {
    let found = file.metadata()?;
    if !found.is_file() || found.nlink() != 1 || found.len() > POINTER_MAX {
        return Ok(None);
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(Some(text))
}

/// [`small_text`] of `path` below `data_dir`; `None` too if it is not there.
fn read_small(data_dir: &Path, path: &Path) -> Result<Option<String>> {
    match open_beneath(data_dir, path.strip_prefix(data_dir)?)? {
        Some(file) => small_text(&file),
        None => Ok(None),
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
    check_ref_file(&wt.store, Path::new("HEAD"))?;
    check_ref_file(&wt.store, &entry.join("HEAD"))?;
    check_packed_refs(&wt.store)?;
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
        let Some(from) = open_beneath(&wt.store, &part)? else {
            continue;
        };
        let shown = wt.store.join(&part);
        copy(
            &from,
            &shown,
            into.as_deref(),
            tree,
            Path::new(""),
            &mut budget,
        )?;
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

/// Copy what belongs to `tree` of an open plain file or directory, `rel` below the part being
/// copied. A link, a second name for a file or a special file is refused, because following or
/// dropping one would copy the wrong thing or lose work.
fn copy(
    from: &File,
    shown: &Path,
    to: Option<&Path>,
    tree: Tree,
    rel: &Path,
    budget: &mut Budget,
) -> Result<()> {
    let found = from.metadata()?;
    if found.is_dir() {
        if rel.components().count() >= DEPTH_MAX {
            bail!("{} is nested too deeply", shown.display());
        }
        if let Some(to) = to {
            std::fs::create_dir_all(to)?;
        }
        for entry in std::fs::read_dir(fd_path(from))? {
            let name = entry?.file_name();
            let next = open_one(&at(from, &name)).with_context(|| {
                format!(
                    "{} is not a plain single-link file",
                    shown.join(&name).display()
                )
            })?;
            let into = to.map(|to| to.join(&name));
            copy(
                &next,
                &shown.join(&name),
                into.as_deref(),
                tree,
                &rel.join(&name),
                budget,
            )?;
        }
        return Ok(());
    }
    if !found.is_file() || found.nlink() != 1 {
        bail!("{} is not a plain single-link file", shown.display());
    }
    match tree {
        Tree::Objects if !is_object(rel) => return Ok(()),
        // What an interrupted git left behind.
        Tree::Refs if shown.extension().is_some_and(|e| e == "lock") => return Ok(()),
        Tree::Refs => {
            let name = Path::new("refs").join(rel);
            let name = name.to_str().filter(|name| ref_name_ok(name));
            anyhow::ensure!(name.is_some(), "{} is not a ref name", shown.display());
            check_ref(from, shown)?;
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
        // Two worktrees of one store share a copy, and an object is read-only once written.
        remove_if_there(to)?;
        // Through the descriptor that was judged, from its start: a ref has been read.
        std::fs::copy(fd_path(from), to).with_context(|| format!("copying {}", shown.display()))?;
    }
    if let (Tree::Objects, Some(id)) = (tree, loose_id(rel)) {
        // The copy where there is one: it is what the node will read.
        let made = to.map_or_else(|| fd_path(from), Path::to_path_buf);
        check_loose(&made, shown, &id, budget)?;
    }
    Ok(())
}

/// Removed by `rm` in a child of the engine's own uid: the copies are shaped by what agents
/// wrote, and no walk of this process's goes into them.
fn remove_staging(staging: &Path) -> Result<()> {
    let (Some(parent), Some(name)) = (staging.parent(), staging.file_name()) else {
        bail!("{} has no parent directory", staging.display());
    };
    let parent = match open_one(parent) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        other => other.with_context(|| format!("opening {}", parent.display()))?,
    };
    let name = CString::new(name.as_bytes())?;
    rm_at(parent.as_fd(), &name, None)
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
