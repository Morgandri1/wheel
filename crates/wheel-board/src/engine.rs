// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! `GET /v1/engine`: what a running engine can do.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use wheel_core::flags::FlagState;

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
    /// Stable ids of the capabilities this deployment honours. Clients ignore ids they do not know.
    pub features: Vec<String>,
    /// Extension node kinds this engine can run. An `extension` node of any other kind is inert.
    #[serde(default)]
    pub node_kinds: Vec<NodeKindSpec>,
    /// The flag set this engine is RUNNING with, resolved when it started. Read-only: a saved
    /// change shows up only after a restart.
    #[serde(default)]
    pub flags: Vec<FlagState>,
}

/// The `project` object of `GET /v1/board`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BoardProject {
    pub id: Uuid,
    /// The flag set the engine is RUNNING with, so the board UI can gate without a second
    /// request. Read-only, and the same list as [`EngineInfo::flags`].
    #[serde(default)]
    pub flags: Vec<FlagState>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A newer client must still read an engine that predates flags.
    #[test]
    fn an_engine_without_flags_reports_none() {
        let info: EngineInfo = serde_json::from_value(serde_json::json!({
            "version": "0.1.0",
            "build": "unknown",
            "api_version": "v1",
            "harnesses": [],
            "profiles": [],
            "features": [],
        }))
        .unwrap();
        assert!(info.flags.is_empty());

        let project: BoardProject = serde_json::from_value(serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000000",
        }))
        .unwrap();
        assert!(project.flags.is_empty());
    }
}
