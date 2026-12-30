// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! What a script leaves running is swept when the node's LAST live run ends.

use std::{path::PathBuf, sync::Arc};

use tokio::{sync::Mutex as AsyncMutex, task::JoinHandle};
use uuid::Uuid;
use wheel_kernel::spawn::NodeUid;

use super::{Supervisor, Sweep};

/// One run of a script node, counted until [`LiveRun::end`] or drop.
pub struct LiveRun {
    supervisor: Arc<Supervisor>,
    node: Uuid,
    run_as: NodeUid,
    /// Held across the sweep, so that no run starts while it is killing.
    live: Arc<AsyncMutex<usize>>,
    scratch: Option<PathBuf>,
    ended: bool,
}

impl LiveRun {
    /// A directory to remove, as the node, when this run ends.
    pub fn remove_at_end(&mut self, scratch: PathBuf) {
        self.scratch = Some(scratch);
    }

    pub async fn end(mut self) {
        let _ = self.release().await;
    }

    /// Its own task, so that an abandoned request still finishes it.
    fn release(&mut self) -> JoinHandle<()> {
        self.ended = true;
        let (supervisor, node, run_as) = (self.supervisor.clone(), self.node, self.run_as);
        let (live, scratch) = (self.live.clone(), self.scratch.take());
        tokio::spawn(async move {
            let mut live = live.lock().await;
            *live -= 1;
            if *live == 0 {
                supervisor.sweep(node, run_as, Sweep::Everything).await;
            }
            // Still locked: the removal runs as the node, and a sweep would
            // kill it.
            let Some(scratch) = scratch else { return };
            if let Err(e) = wheel_kernel::as_node::remove_tree(run_as, &scratch).await {
                tracing::warn!(dir = %scratch.display(), error = %e, "could not remove a run's scratch");
            }
        })
    }
}

impl Drop for LiveRun {
    fn drop(&mut self) {
        if !self.ended {
            drop(self.release());
        }
    }
}

impl Supervisor {
    /// Waits out a sweep of this node's uid, so call it before anything runs
    /// as the node.
    pub async fn begin_script_run(self: &Arc<Self>, node: Uuid, run_as: NodeUid) -> LiveRun {
        let live = self
            .script_runs
            .lock()
            .unwrap()
            .entry(node)
            .or_default()
            .clone();
        *live.lock().await += 1;
        LiveRun {
            supervisor: self.clone(),
            node,
            run_as,
            live,
            scratch: None,
            ended: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Semaphore;

    /// A supervisor whose sweeps are counted, and wait for a permit.
    fn rig() -> (Arc<Supervisor>, Arc<AtomicUsize>, Arc<Semaphore>) {
        let state = wheel_kernel::db::open_memory().unwrap();
        let cfg = Arc::new(wheel_kernel::config::Config {
            project_id: Uuid::new_v4(),
            engine_secret: "0123456789abcdef".into(),
            vault_key: None,
            data_dir: std::env::temp_dir().join(format!("wheel-runs-{}", Uuid::new_v4())),
            listen: wheel_board::ListenAddr::parse("tcp://127.0.0.1:7999").unwrap(),
            json_logs: false,
            tool_allow_hosts: Vec::new(),
            startup_deadline_secs: wheel_kernel::config::DEFAULT_STARTUP_DEADLINE_SECS,
            harness_auth: wheel_kernel::config::HarnessAuthPolicy::default(),
            script_execution_enabled: true,
            ingress_diagnostic_logging: false,
        });
        let supervisor = Arc::new(Supervisor::new(
            cfg,
            Arc::new(std::sync::Mutex::new(state)),
            Arc::new(wheel_kernel::events::Bus::new()),
        ));
        let swept = Arc::new(AtomicUsize::new(0));
        let permits = Arc::new(Semaphore::new(0));
        let (seen, gate) = (swept.clone(), permits.clone());
        *supervisor.sweeper.lock().unwrap() = Arc::new(move |_| {
            let (seen, gate) = (seen.clone(), gate.clone());
            Box::pin(async move {
                seen.fetch_add(1, Ordering::SeqCst);
                gate.acquire().await.unwrap().forget();
            })
        });
        (supervisor, swept, permits)
    }

    fn me() -> NodeUid {
        NodeUid::for_slot(0).unwrap()
    }

    #[tokio::test]
    async fn only_the_last_of_two_overlapping_runs_sweeps() {
        let (supervisor, swept, permits) = rig();
        let node = Uuid::new_v4();
        let first = supervisor.begin_script_run(node, me()).await;
        let second = supervisor.begin_script_run(node, me()).await;
        permits.add_permits(1);

        first.end().await;
        assert_eq!(swept.load(Ordering::SeqCst), 0);
        second.end().await;
        assert_eq!(swept.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_run_cannot_start_until_the_sweep_is_over() {
        let (supervisor, swept, permits) = rig();
        let node = Uuid::new_v4();
        // Dropped, as an abandoned request's run is.
        drop(supervisor.begin_script_run(node, me()).await);
        while swept.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }

        let next = tokio::spawn({
            let supervisor = supervisor.clone();
            async move { supervisor.begin_script_run(node, me()).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!next.is_finished(), "a run started during the sweep");

        permits.add_permits(2);
        next.await.unwrap().end().await;
        assert_eq!(swept.load(Ordering::SeqCst), 2);
    }
}
