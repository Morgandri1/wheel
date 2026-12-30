//! Making room on disk before an agent starts, and after it parks.

use std::path::{Path, PathBuf};

use uuid::Uuid;
use wheel_kernel::{
    as_node::{self, Usage},
    db,
    spawn::NodeUid,
};

use super::Supervisor;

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

impl Supervisor {
    fn node_scratch(&self, node: Uuid) -> PathBuf {
        // Twelve characters keep socket paths under it short enough to bind.
        self.scratch_root().join(&node.simple().to_string()[..12])
    }

    /// `Err` with the reason when this agent may not start for want of disk.
    pub(super) async fn make_room(&self, run_as: NodeUid, agent: Uuid) -> Result<(), String> {
        self.disk.check_data_free(&self.cfg.data_dir)?;
        // Without a split the scratch is one shared tree, and nothing is a node's to trim.
        if run_as.uid().is_none() {
            return Ok(());
        }
        let mine = self.trim_over_cap(run_as, agent).await;
        let slots = db::slots::all(&self.db.lock().unwrap()).map_err(|e| e.to_string())?;
        let mut others = Vec::new();
        for slot in slots.iter().filter(|s| !s.retired && s.node != agent) {
            let Ok(uid) = NodeUid::for_slot(slot.slot) else {
                continue;
            };
            let known = self.scratch_used.lock().unwrap().get(&slot.node).copied();
            let used = match known {
                Some(used) => used,
                None => self.record(slot.node, measure(uid, &self.node_scratch(slot.node)).await),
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
        let tmp = self.node_scratch(agent).join("tmp");
        if let Err(e) = as_node::remove_tree(run_as, &tmp).await {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(%agent, error = %e, "could not empty a parked agent's temporary files");
            }
        }
        self.trim_over_cap(run_as, agent).await;
    }

    async fn trim_over_cap(&self, run_as: NodeUid, node: Uuid) -> u64 {
        let used = measure(run_as, &self.node_scratch(node)).await;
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
        self.record(node, measure(run_as, &own).await)
    }

    fn record(&self, node: Uuid, used: u64) -> u64 {
        self.scratch_used.lock().unwrap().insert(node, used);
        used
    }
}
