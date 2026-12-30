//! Making room on disk before an agent starts, and after it parks.

use std::path::{Path, PathBuf};

use std::os::unix::fs::MetadataExt;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use uuid::Uuid;
use wheel_board::{NodeType, WireType, Workspace};
use wheel_kernel::{
    as_node::{self, Usage},
    db::{self, board},
    layout,
    spawn::{self, NodeUid},
};

use super::workspace::Mirrors;
use super::{mirror, Supervisor};

/// `current`, then each other recorded mirror that is still a directory under `root`, owned as
/// `root` is: by the fetch uid.
fn lenders(root: &Path, current: PathBuf, recorded: &[String]) -> Vec<PathBuf> {
    let owner = std::fs::symlink_metadata(root).map(|m| m.uid()).ok();
    let kept = |name: &&String| {
        let hex = |b| matches!(b, b'0'..=b'9' | b'a'..=b'f');
        name.len() == 32
            && name.bytes().all(hex)
            && std::fs::symlink_metadata(root.join(name))
                .is_ok_and(|m| m.is_dir() && Some(m.uid()) == owner)
    };
    let earlier: Vec<_> = recorded
        .iter()
        .filter(kept)
        .map(|name| root.join(name))
        .filter(|mirror| *mirror != current)
        .collect();
    std::iter::once(current).chain(earlier).collect()
}

/// What the node's scratch occupies. Anything that cannot be counted is over every cap.
async fn measure(run_as: NodeUid, dir: &Path) -> u64 {
    match as_node::usage(run_as, dir).await {
        Ok(Usage::Bytes(n)) => n,
        Ok(Usage::OverBound) => u64::MAX,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => {
            tracing::warn!(dir = %dir.display(), error = %e, "could not measure a node's scratch");
            u64::MAX
        }
    }
}

/// The prefix of an entry set aside in the scratch root.
const QUARANTINE: &str = ".quarantine-";

/// Every entry directly in the scratch root, and who owns it. A node can make one under any name.
fn entries(root: &Path) -> std::io::Result<Vec<(PathBuf, u32)>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let path = entry?.path();
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => found.push((path, meta.uid())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(found)
}

fn is_quarantine(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with(QUARANTINE))
}

/// Move aside anything at `own` that is not a directory of `uid`'s, so that the node's own child
/// makes a fresh one. Returns who owned what was moved; nothing is deleted. `own`'s parent is the
/// engine's and sticky, so only the engine and the entry's owner can move it.
fn set_aside(own: &Path, uid: u32) -> std::io::Result<Option<u32>> {
    let found = match std::fs::symlink_metadata(own) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    if found.is_dir() && found.uid() == uid {
        return Ok(None);
    }
    let aside = own.with_file_name(format!("{QUARANTINE}{}", Uuid::new_v4().simple()));
    std::fs::rename(own, aside)?;
    Ok(Some(found.uid()))
}

/// Rename a deleted node's workspace aside, under its id. Nothing is deleted.
fn retire(own: &Path, node: Uuid) -> std::io::Result<Option<PathBuf>> {
    match std::fs::symlink_metadata(own) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    let at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let retired = own.with_file_name(format!(".retired-{node}-{at}"));
    std::fs::rename(own, &retired)?;
    Ok(Some(retired))
}

impl Supervisor {
    /// Keep a deleted agent's work out of the way of the next agent of its name. Call it under the
    /// database lock that deletes the node, so that agent cannot exist yet.
    pub fn retire_workspace(&self, name: &str, node: Uuid) -> std::io::Result<Option<PathBuf>> {
        retire(&self.cfg.workspace_dir(name), node)
    }

    /// Point each git store at its retired checkout, or the next `worktree prune` of that store
    /// forgets the checkout's HEAD and index.
    pub async fn reconnect_checkouts(
        &self,
        run_as: NodeUid,
        node: Uuid,
        retired: &Path,
        workspaces: &[Workspace],
    ) {
        let run_dir = self.cfg.node_run_dir(node);
        super::workspace::reconnect(run_as, &run_dir, retired, workspaces).await;
    }

    fn node_scratch(&self, node: Uuid) -> PathBuf {
        // Twelve characters keep socket paths under it short enough to bind.
        self.scratch_root().join(super::scratch_key(node))
    }

    /// Checked before every use: another project's uid, or a redeploy, can change what is there.
    fn check_scratch_roots(&self) -> Result<(), String> {
        let Some(block) = spawn::uid_block() else {
            return Ok(());
        };
        let project = self.scratch_root();
        let root = project.parent().unwrap_or(&project);
        let (uid, gid) = layout::PROJECT_SCRATCH.owner.ids(block);
        layout::verify_chain(&[
            (root, 0, 0, layout::SCRATCH_ROOT_MODE),
            (&project, uid, gid, layout::PROJECT_SCRATCH.mode),
        ])
        .map_err(|e| format!("scratch_root_untrusted: {e}"))
    }

    /// `ws/<name>` is keyed by a name, so what is there may be a deleted node's, or planted by
    /// any agent before this one existed. Without a split there is one uid and nothing to tell.
    pub fn claim_workspace(&self, name: &str, run_as: NodeUid) -> std::io::Result<()> {
        let Some(uid) = run_as.uid() else {
            return Ok(());
        };
        if let Some(owner) = set_aside(&self.cfg.workspace_dir(name), uid)? {
            tracing::warn!(
                event = "workspace_set_aside",
                workspace = name,
                owner,
                "moved aside a workspace this node does not own"
            );
        }
        Ok(())
    }

    /// Fetch, as the fetch uid, a mirror for each workspace still to be checked out, with the
    /// credential its `vault_ref` names and no other. The token never reaches the node.
    pub(super) async fn mirror_workspaces(
        &self,
        agent: Uuid,
        ws_root: &Path,
        workspaces: &[Workspace],
    ) -> Mirrors {
        let mut mirrors = Mirrors::new();
        for ws in workspaces {
            let Some(src) = &ws.git else { continue };
            // A checkout that is there is left alone, so nothing needs fetching for it.
            let checked_out = wheel_board::normalize_chest_key(&ws.path)
                .is_ok_and(|rel| ws_root.join(rel).join(".git").exists());
            let wanted = (src.url.clone(), src.vault_ref.clone());
            if checked_out || mirrors.contains_key(&wanted) {
                continue;
            }
            let fetched = self.mirrored(agent, &src.url, src.vault_ref.as_deref());
            let lent = fetched
                .await
                .and_then(|current| self.borrow(agent, &src.url, current));
            mirrors.insert(wanted, lent.map_err(|e| format!("{e:#}")));
        }
        mirrors
    }

    /// Every mirror the agent's store of `url` is to borrow from, `current` first.
    fn borrow(&self, agent: Uuid, url: &str, current: PathBuf) -> anyhow::Result<Vec<PathBuf>> {
        let name = current
            .file_name()
            .and_then(|n| n.to_str())
            .context("a mirror has a name")?;
        let recorded = board::record_borrow(&self.db.lock().unwrap(), agent, url, name)
            .context("recording which mirror a store borrows from")?;
        let root = self.cfg.data_dir.join(layout::MIRROR.name);
        Ok(lenders(&root, current, &recorded))
    }

    pub(super) async fn mirrored(
        &self,
        agent: Uuid,
        url: &str,
        vault_ref: Option<&str>,
    ) -> anyhow::Result<PathBuf> {
        let mirror_root = self.cfg.data_dir.join(layout::MIRROR.name);
        let fetch_run = self.cfg.data_dir.join(layout::FETCH_RUN.name);
        let (credential, token) = self.mirror_credential(agent, vault_ref)?;
        let salt = mirror::salt(&self.cfg.data_dir.join(layout::ENGINE_TMP.name))?;
        let key = mirror::Key {
            salt: &salt,
            credential: &credential,
        };
        match mirror::fetch(&mirror_root, &fetch_run, url, key, token.as_deref()).await {
            Ok(repo) => Ok(repo),
            Err(e) => {
                let repo = mirror::existing(&mirror_root, url, key);
                if repo.is_some() {
                    tracing::warn!(error = %format!("{e:#}"), "using a mirror that could not be refreshed");
                }
                repo.ok_or(e)
            }
        }
    }

    /// The credential's name and its token. A vault counts only while the agent is wired to read
    /// it.
    pub(super) fn mirror_credential(
        &self,
        agent: Uuid,
        vault_ref: Option<&str>,
    ) -> anyhow::Result<(String, Option<String>)> {
        let Some(reference) = vault_ref else {
            return Ok(("anon".to_string(), None));
        };
        let (vault, key) = wheel_board::Fill::parse_vault_ref(reference).with_context(|| {
            format!("the workspace's vault_ref {reference:?} is not <vault>/<key>")
        })?;
        let vk = self.vault_key().context("this engine has no vault key")?;
        let conn = self.db.lock().unwrap();
        let node = board::get_by_name(&conn, vault)?
            .filter(|node| node.node_type() == NodeType::Vault)
            .with_context(|| format!("there is no vault {vault}"))?;
        let wired = board::wires_from(&conn, agent)?
            .iter()
            .any(|wire| wire.to == node.id && wire.wire_type == WireType::Read);
        anyhow::ensure!(
            wired,
            "workspace_vault_unwired: the agent has no read wire to vault {vault}"
        );
        let token = wheel_kernel::vault::get(&conn, vk, node.id, key)?
            .with_context(|| format!("vault {vault} has no {key}"))?;
        Ok((format!("vault:{}/{key}", node.id), Some(token)))
    }

    /// `Err` with the reason when this agent may not start for want of disk.
    pub(super) async fn make_room(&self, run_as: NodeUid, agent: Uuid) -> Result<(), String> {
        self.disk.check_data_free(&self.cfg.data_dir)?;
        // Without a split the scratch is one shared tree, and nothing is a node's to trim.
        let Some(uid) = run_as.uid() else {
            return Ok(());
        };
        self.check_scratch_roots()?;
        let slots = db::slots::all(&self.db.lock().unwrap()).map_err(|e| e.to_string())?;
        // Before this start sets anything aside, so what it does stays to be looked at.
        self.remove_quarantines(&slots).await;
        let own = self.node_scratch(agent);
        let squatter = set_aside(&own, uid)
            .map_err(|e| format!("scratch_root_untrusted: {}: {e}", own.display()))?;
        if let Some(squatter) = squatter {
            tracing::warn!(
                event = "scratch_quarantined",
                %agent,
                squatter,
                "moved aside a scratch directory this node does not own"
            );
            let why = format!("moved aside a scratch directory that uid {squatter} had made");
            let conn = self.db.lock().unwrap();
            super::log_line_bus(&self.events, &conn, agent, "engine", &why);
        }
        let mine = self.trim_over_cap(run_as, agent).await;
        let mut others = Vec::new();
        for slot in slots.iter().filter(|s| s.node != agent) {
            let Ok(uid) = NodeUid::for_slot(slot.slot) else {
                continue;
            };
            let known = self.scratch_used.lock().unwrap().get(&slot.node).copied();
            let used = match known {
                Some(used) => used,
                None => self.record(slot.node, self.held(uid).await),
            };
            others.push((used, uid, slot.node));
        }
        let total = |others: &[(u64, NodeUid, Uuid)]| {
            others
                .iter()
                .fold(mine, |sum, (used, ..)| sum.saturating_add(*used))
        };

        others.sort_by_key(|(used, ..)| std::cmp::Reverse(*used));
        for i in 0..others.len() {
            if total(&others) <= self.disk.project_cap {
                break;
            }
            let (used, uid, node) = others[i];
            if used == 0 {
                continue;
            }
            let slot = self.slot(node).await;
            // Held while trimming, so it cannot start under us. A busy one is left alone, which
            // also means two starts trimming for each other cannot deadlock.
            let Ok(guard) = slot.try_lock() else {
                continue;
            };
            if guard.is_none() {
                others[i].0 = self.trim_target(uid, node).await;
            }
        }
        let total = total(&others);
        if total > self.disk.project_cap {
            return Err(format!(
                "scratch_full: the project's scratch holds {total} bytes, over its cap of {}",
                self.disk.project_cap
            ));
        }
        Ok(())
    }

    /// Empty the parked node's temporary files and trim it if it is over its cap.
    pub(super) async fn tidy_parked(&self, run_as: NodeUid, agent: Uuid) {
        if run_as.uid().is_none() {
            return;
        }
        if let Err(reason) = self.check_scratch_roots() {
            tracing::error!(%agent, %reason, "not tidying a parked agent's scratch");
            return;
        }
        let tmp = self.node_scratch(agent).join("tmp");
        if let Err(e) = as_node::remove_tree(run_as, &tmp).await {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(%agent, error = %e, "could not empty a parked agent's temporary files");
            }
        }
        self.trim_over_cap(run_as, agent).await;
    }

    /// Everything in the scratch root that `run_as` owns, whatever it is called.
    async fn held(&self, run_as: NodeUid) -> u64 {
        let listed = entries(&self.scratch_root());
        let Ok(found) = listed else {
            tracing::warn!("could not list the scratch root");
            return u64::MAX;
        };
        let mut used = 0u64;
        for (path, owner) in found {
            if run_as.uid() == Some(owner) {
                used = used.saturating_add(measure(run_as, &path).await);
            }
        }
        used
    }

    /// Removed as their owners, the only ones besides root who can.
    async fn remove_quarantines(&self, slots: &[db::slots::Slot]) {
        let Ok(found) = entries(&self.scratch_root()) else {
            return;
        };
        for (path, owner) in found.into_iter().filter(|(path, _)| is_quarantine(path)) {
            let Some(run_as) = slots
                .iter()
                .filter_map(|slot| NodeUid::for_slot(slot.slot).ok())
                .find(|run_as| run_as.uid() == Some(owner))
            else {
                continue;
            };
            if let Err(e) = as_node::remove_tree(run_as, &path).await {
                tracing::warn!(dir = %path.display(), owner, error = %e, "could not remove a quarantined directory");
            }
        }
    }

    async fn trim_over_cap(&self, run_as: NodeUid, node: Uuid) -> u64 {
        let used = self.held(run_as).await;
        if used > self.disk.node_cap {
            return self.trim_target(run_as, node).await;
        }
        self.record(node, used)
    }

    /// Remove the node's build output, which a build remakes. Its caches stay.
    async fn trim_target(&self, run_as: NodeUid, node: Uuid) -> u64 {
        let own = self.node_scratch(node);
        match as_node::remove_tree(run_as, &own.join("target")).await {
            Ok(()) => {
                tracing::warn!(event = "scratch_trimmed", %node, "removed a node's build output")
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(%node, error = %e, "could not trim a node's scratch"),
        }
        self.record(node, self.held(run_as).await)
    }

    fn record(&self, node: Uuid, used: u64) -> u64 {
        self.scratch_used.lock().unwrap().insert(node, used);
        used
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_entry_of_the_scratch_root_is_attributed_to_its_owner_without_following_it() {
        let root = std::env::temp_dir().join(format!("wheel-room-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(root.join(".quarantine-1")).unwrap();
        std::fs::write(root.join("any name"), "x").unwrap();
        std::os::unix::fs::symlink("/", root.join("link")).unwrap();
        let me = std::fs::symlink_metadata(&root).unwrap().uid();

        let found = entries(&root).unwrap();

        assert_eq!(found.len(), 3);
        assert!(found.iter().all(|(_, owner)| *owner == me), "{found:?}");
        let aside: Vec<_> = found.iter().filter(|(p, _)| is_quarantine(p)).collect();
        assert_eq!(aside.len(), 1);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_scratch_the_node_does_not_own_is_moved_aside_and_never_followed() {
        let root = std::env::temp_dir().join(format!("wheel-room-{}", Uuid::new_v4().simple()));
        let own = root.join("node");
        std::fs::create_dir_all(&own).unwrap();
        let me = std::fs::symlink_metadata(&own).unwrap().uid();

        let set_aside = |own: &Path, uid| set_aside(own, uid).unwrap();
        assert_eq!(set_aside(&own, me), None);
        assert!(own.is_dir());
        assert_eq!(set_aside(&own, me.wrapping_add(1)), Some(me));
        assert!(!own.exists());
        assert_eq!(set_aside(&own, me), None);

        let target = root.join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("kept"), "x").unwrap();
        std::os::unix::fs::symlink(&target, &own).unwrap();
        assert_eq!(set_aside(&own, me), Some(me));
        assert!(std::fs::symlink_metadata(&own).is_err());
        assert!(target.join("kept").exists());

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn only_a_recorded_directory_under_the_mirror_root_lends() {
        let root = std::env::temp_dir().join(format!("wheel-lenders-{}", Uuid::new_v4()));
        let [current, old, linked, gone] = ["a", "b", "c", "d"].map(|c| c.repeat(32));
        std::fs::create_dir_all(root.join(&current)).unwrap();
        std::fs::create_dir(root.join(&old)).unwrap();
        std::os::unix::fs::symlink(&root, root.join(&linked)).unwrap();
        let recorded = [current.clone(), old.clone(), linked, gone, "..".into()];
        assert_eq!(
            lenders(&root, root.join(&current), &recorded),
            [root.join(&current), root.join(&old)]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
