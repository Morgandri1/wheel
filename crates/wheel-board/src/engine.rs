// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! `GET /v1/engine`: what a running engine can do.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::extension::NodeKindSpec;

/// The capabilities of a running engine, as deployed.
///
/// Node configs reject unknown fields, so a client checks `features` before
/// sending an optional one. Clients ignore fields they do not know.
// Not `deny_unknown_fields`: a newer engine extends this document, and an
// older client must still read it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EngineInfo {
    /// The engine crate version, compiled in.
    pub version: String,
    /// The commit this binary was built from, or `unknown` for an unstamped build.
    pub build: String,
    /// The control-plane contract version, `v1`.
    pub api_version: String,
    /// Harnesses this build can run. A modelled harness without a driver is absent.
    pub harnesses: Vec<String>,
    /// Spawn profiles this build supports.
    pub profiles: Vec<String>,
    /// Whether `script` nodes run: `off`, `isolated` or `trusted`, as the operator set it.
    /// Absent from an older engine.
    #[serde(default)]
    pub script_execution: String,
    /// Stable ids of the capabilities this deployment honours. Clients ignore ids they do not know.
    pub features: Vec<String>,
    /// Extension node kinds this engine can run. An `extension` node of any other kind is inert.
    #[serde(default)]
    pub node_kinds: Vec<NodeKindSpec>,
    /// `engine_split` when nothing a node runs can write the engine's state,
    /// `shared_uid` when children run as the engine's own user. Empty from an
    /// engine that does not say.
    #[serde(default)]
    pub isolation: String,
}
