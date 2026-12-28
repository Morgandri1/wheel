// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! [`EngineControl`] over a running [`Supervisor`].
//!
//! The traits are in the kernel; the implementation that drives an actual
//! supervisor lives here, with the supervisor, so the kernel does not depend on
//! the extension that supplies it.

use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use uuid::Uuid;
use wheel_board::MessageSender;
use wheel_kernel::db::{board, messages};
use wheel_kernel::update::{BoxFuture, EngineControl};

use crate::supervisor::Supervisor;

pub struct SupervisorControl {
    supervisor: Arc<Supervisor>,
    db: Arc<Mutex<Connection>>,
}

impl SupervisorControl {
    pub fn new(supervisor: Arc<Supervisor>, db: Arc<Mutex<Connection>>) -> Self {
        Self { supervisor, db }
    }
}

impl EngineControl for SupervisorControl {
    fn pause(&self) {
        self.supervisor.pause_turns();
    }

    fn busy(&self) -> BoxFuture<'_, Vec<String>> {
        Box::pin(async move {
            let ids = self.supervisor.busy_agents().await;
            let Ok(conn) = self.db.lock() else {
                return ids.iter().map(Uuid::to_string).collect();
            };
            ids.into_iter()
                .map(|id| {
                    board::get(&conn, id)
                        .ok()
                        .flatten()
                        .map(|n| n.name.to_string())
                        .unwrap_or_else(|| id.to_string())
                })
                .collect()
        })
    }

    fn resume(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move { self.supervisor.resume_turns().await })
    }

    fn post_system(&self, agent: Uuid, body: String) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            let queued = match self.db.lock() {
                Ok(conn) => messages::enqueue(
                    &conn,
                    MessageSender::System,
                    agent,
                    body,
                    None,
                    None,
                )
                .map_err(|e| tracing::warn!(%agent, error = %e, "could not queue an update notice"))
                .is_ok(),
                Err(_) => false,
            };
            if queued {
                if let Err(e) = self.supervisor.deliver(agent).await {
                    tracing::warn!(%agent, error = %e, "queued an update notice but could not deliver it yet");
                }
            }
            queued
        })
    }
}
