// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The seam between an engine and whatever updates its deployment
//! (docs/proposals/auto-update.md).
//!
//! An engine with no hook is one whose deployment does not update itself, and
//! every surface says so. `wheeld` supplies a hook in-process. A multi-process
//! host would implement [`EngineControl`] over control-plane routes instead;
//! the operations are the same five.
//!
//! The traits live here, in the kernel, because both the control plane (which
//! holds a `dyn UpdateHook`) and the extension that supplies one need them
//! without depending on each other.

use std::{future::Future, pin::Pin, sync::Weak};

use uuid::Uuid;
use wheel_board::UpdateNotice;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The agent asking. Only an agent: an endpoint can trigger a script, so a
/// script that could ask would hand the internet a restart lever.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Requester {
    pub project: Uuid,
    pub node: Uuid,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestOutcome {
    Accepted(Option<UpdateNotice>),
    AlreadyRequested(Option<UpdateNotice>),
    NothingToDo,
    Refused(String),
}

pub trait UpdateHook: Send + Sync {
    /// A read of cached state; may start a rate-limited check in the background.
    fn notice(&self) -> Option<UpdateNotice>;
    fn request(&self, from: Requester) -> RequestOutcome;
    /// Called on every engine start, so the updater can drain it and reach its agents.
    fn attach(&self, project: Uuid, engine: Weak<dyn EngineControl>);
}

/// What an updater may do to a running engine. Nothing here can end a turn.
///
/// Stopping the agents is NOT here on purpose: that is the supervisor's
/// `shutdown`, which the daemon already runs on its way out. The updater's job
/// is only to bring the board to a quiet point and then let that shutdown
/// happen — so there is one path that stops an agent, not two.
pub trait EngineControl: Send + Sync {
    /// Stop starting turns. A turn already in flight runs to completion.
    fn pause(&self);
    /// Names of agents that are mid-turn or mid-spawn.
    fn busy(&self) -> BoxFuture<'_, Vec<String>>;
    /// Start turns again and deliver what queued meanwhile: the abort path.
    fn resume(&self) -> BoxFuture<'_, ()>;
    /// Queue a `system`-type message to an agent and deliver it.
    fn post_system(&self, agent: Uuid, body: String) -> BoxFuture<'_, bool>;
}
