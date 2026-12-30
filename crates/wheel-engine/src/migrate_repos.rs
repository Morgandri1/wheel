// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Gives each node a private copy of the git store its worktrees lived in, before the host takes
//! the shared one away: the node's branches, stashes and index are only there.
//!
//! No git is run, because the old store's config and hooks were agent-writable and the engine uid
//! holds the database. Only plain files are copied, no link is followed, and the store's config,
//! hooks and `info/` stay behind. Nothing else is running, so nothing changes under the walk.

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

/// Either every agent's worktrees are copied and then repointed, or nothing is repointed.
pub fn privatise(data_dir: &Path, agents: &[Agent]) -> Result<()> {
    let found = worktrees(data_dir, agents)?;
    for wt in &found {
        copy_store(wt).with_context(|| {
            format!(
                "migration_workspace_failed: copying the store behind {}",
                wt.pointer.display()
            )
        })?;
    }
    for wt in &found {
        let gitdir = wt.private.join("worktrees").join(&wt.entry);
        let next = wt.pointer.with_extension("uid-split");
        remove_if_there(&next)?;
        std::fs::write(&next, format!("gitdir: {}\n", gitdir.display()))?;
        std::fs::rename(&next, &wt.pointer)
            .with_context(|| format!("repointing {}", wt.pointer.display()))?;
    }
    Ok(())
}

/// Every worktree of a shared store that an agent's workspace still points at.
fn worktrees(data_dir: &Path, agents: &[Agent]) -> Result<Vec<Worktree>> {
    let repos = data_dir.join("repos");
    let mut found = Vec::new();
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
            let Some(agent) = agents
                .iter()
                .find(|a| inside(&pointer, &data_dir.join("ws").join(&a.name)))
            else {
                continue;
            };
            // Gone, or repointed by an earlier run.
            let points_here = read_small(&pointer)?.is_some_and(|text| {
                text.trim_end()
                    .strip_prefix("gitdir: ")
                    .is_some_and(|to| Path::new(to) == entry)
            });
            if !points_here {
                continue;
            }
            let url = agent
                .urls
                .iter()
                .find(|url| store_dir(&repos, url) == store)
                .with_context(|| {
                    format!(
                        "migration_workspace_failed: {} is a worktree of {}, which no workspace \
                         of {} names",
                        pointer.display(),
                        store.display(),
                        agent.name
                    )
                })?;
            found.push(Worktree {
                private: repos.join(agent.node.to_string()).join(store_name),
                entry: entry.file_name().unwrap_or_default().to_os_string(),
                store: store.clone(),
                url: url.clone(),
                pointer,
            });
        }
    }
    Ok(found)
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

fn copy_store(wt: &Worktree) -> Result<()> {
    let config = config(&wt.url)?;
    let entry = Path::new("worktrees").join(&wt.entry);
    std::fs::create_dir_all(wt.private.join(&entry))?;
    for part in [
        PathBuf::from("HEAD"),
        "packed-refs".into(),
        "objects".into(),
        "refs".into(),
        "logs".into(),
        entry.join("HEAD"),
        entry.join("index"),
        entry.join("logs"),
    ] {
        copy(&wt.store.join(&part), &wt.private.join(&part))?;
    }
    // A store borrowing from elsewhere must not bring that along.
    for borrowed in ["objects/info/alternates", "objects/info/http-alternates"] {
        remove_if_there(&wt.private.join(borrowed))?;
    }
    remove_if_there(&wt.private.join("config"))?;
    std::fs::write(wt.private.join("config"), config)?;
    std::fs::write(
        wt.private.join(&entry).join("gitdir"),
        format!("{}\n", wt.pointer.display()),
    )?;
    std::fs::write(wt.private.join(&entry).join("commondir"), "../..\n")?;
    Ok(())
}

/// Copy a plain file or a tree of them. Absent is fine; a link, a second name for a file or a
/// special file is not, because following or dropping one would copy the wrong thing or lose work.
fn copy(from: &Path, to: &Path) -> Result<()> {
    let found = match std::fs::symlink_metadata(from) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        other => other.with_context(|| format!("inspecting {}", from.display()))?,
    };
    if found.is_dir() {
        std::fs::create_dir_all(to)?;
        for entry in std::fs::read_dir(from)? {
            let name = entry?.file_name();
            copy(&from.join(&name), &to.join(&name))?;
        }
        return Ok(());
    }
    if !found.is_file() || found.nlink() != 1 {
        bail!("{} is not a plain single-link file", from.display());
    }
    // Objects are read-only, so a copy from an earlier run cannot be written over.
    remove_if_there(to)?;
    std::fs::copy(from, to).with_context(|| format!("copying {}", from.display()))?;
    Ok(())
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
