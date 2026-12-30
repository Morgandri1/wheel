// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The runs of one script node happen one at a time, and each ends by sweeping
//! the node's uid, so that nothing a run left outlives it or sees the next.

use std::{path::PathBuf, sync::Arc};

use tokio::{sync::OwnedMutexGuard, task::JoinHandle};
use uuid::Uuid;
use wheel_kernel::spawn::NodeUid;

use super::{Supervisor, Sweep};

/// One run of a script node: the only one until [`ScriptRun::end`] or drop.
pub struct ScriptRun {
    supervisor: Arc<Supervisor>,
    node: Uuid,
    run_as: NodeUid,
    /// Taken by the task that ends the run, and held by it to the last.
    turn: Option<OwnedMutexGuard<()>>,
    scratch: Option<PathBuf>,
}

impl ScriptRun {
    /// A directory to remove, as the node, when this run ends.
    pub fn remove_at_end(&mut self, scratch: PathBuf) {
        self.scratch = Some(scratch);
    }

    pub async fn end(mut self) {
        if let Some(ending) = self.release() {
            let _ = ending.await;
        }
    }

    /// Its own task, so that an abandoned request still finishes it.
    fn release(&mut self) -> Option<JoinHandle<()>> {
        let turn = self.turn.take()?;
        let (supervisor, node, run_as) = (self.supervisor.clone(), self.node, self.run_as);
        let scratch = self.scratch.take();
        Some(tokio::spawn(async move {
            let _turn = turn;
            // A failure is kept against the node, and refuses its next run.
            let _ = supervisor.sweep(node, run_as, Sweep::Everything).await;
            // After the sweep, which would kill a removal running as the node.
            let Some(scratch) = scratch else { return };
            if let Err(e) = wheel_kernel::as_node::remove_tree(run_as, &scratch).await {
                tracing::warn!(dir = %scratch.display(), error = %e, "could not remove a run's scratch");
            }
        }))
    }
}

impl Drop for ScriptRun {
    fn drop(&mut self) {
        drop(self.release());
    }
}

impl Supervisor {
    /// Waits for the node's earlier run to have ended and been swept, so call
    /// it before anything runs as the node.
    pub async fn begin_script_run(
        self: &Arc<Self>,
        node: Uuid,
        run_as: NodeUid,
    ) -> std::io::Result<ScriptRun> {
        let turns = self
            .script_runs
            .lock()
            .unwrap()
            .entry(node)
            .or_default()
            .clone();
        let turn = turns.lock_owned().await;
        if self.unswept.lock().unwrap().contains_key(&node) {
            self.sweep(node, run_as, Sweep::Everything).await?;
        }
        Ok(ScriptRun {
            supervisor: self.clone(),
            node,
            run_as,
            turn: Some(turn),
            scratch: None,
        })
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
            script_execution: wheel_kernel::config::ScriptExec::Isolated,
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
                Ok(())
            })
        });
        (supervisor, swept, permits)
    }

    fn me() -> NodeUid {
        NodeUid::for_slot(0).unwrap()
    }

    #[tokio::test]
    async fn a_nodes_next_run_waits_out_the_last_ones_sweep_and_others_do_not() {
        let (supervisor, swept, permits) = rig();
        let node = Uuid::new_v4();
        // Dropped, as an abandoned request's run is.
        drop(supervisor.begin_script_run(node, me()).await.unwrap());
        while swept.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }

        let next = tokio::spawn({
            let supervisor = supervisor.clone();
            async move { supervisor.begin_script_run(node, me()).await.unwrap() }
        });
        let other = supervisor
            .begin_script_run(Uuid::new_v4(), me())
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!next.is_finished(), "a run started during the sweep");

        permits.add_permits(3);
        next.await.unwrap().end().await;
        other.end().await;
        assert_eq!(swept.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn what_a_run_left_is_gone_before_the_next_one_starts() {
        use std::os::unix::process::CommandExt;

        let (supervisor, _, _) = rig();
        let mut command = std::process::Command::new("sleep");
        command.arg("60");
        // SAFETY: setsid is async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let left = Arc::new(std::sync::Mutex::new(command.spawn().unwrap()));
        let victim = left.clone();
        *supervisor.sweeper.lock().unwrap() = Arc::new(move |_| {
            let victim = victim.clone();
            Box::pin(async move {
                let mut victim = victim.lock().unwrap();
                victim.kill().ok();
                victim.wait().ok();
                Ok(())
            })
        });
        let node = Uuid::new_v4();
        let first = supervisor.begin_script_run(node, me()).await.unwrap();
        let second = tokio::spawn({
            let (supervisor, left) = (supervisor.clone(), left.clone());
            async move {
                let run = supervisor.begin_script_run(node, me()).await.unwrap();
                let gone = left.lock().unwrap().try_wait().unwrap().is_some();
                run.end().await;
                gone
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!second.is_finished(), "two runs of one script at once");
        first.end().await;
        assert!(second.await.unwrap(), "the leftover outlived its run");
    }
}
