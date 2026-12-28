// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! `extension` nodes: the one node type through which compiled-in extensions add node kinds
//! (docs/proposals/extension-nodes.md).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::node::NodeType;
use crate::wire::WireType;

/// Largest `settings` object, serialised.
pub const MAX_EXTENSION_SETTINGS_BYTES: usize = 64 * 1024;

/// A kind's settings. Opaque to the core: it may not hold secrets or vault references.
pub type Settings = Map<String, Value>;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid {what} id {value:?}: use lowercase letters, digits and {extra}, at most {max}")]
pub struct IdError {
    what: &'static str,
    value: String,
    extra: &'static str,
    max: usize,
}

macro_rules! id_type {
    ($(#[$doc:meta])* $name:ident, $what:literal, $max:literal, $punct:expr, $extra:literal) => {
        $(#[$doc])*
        #[derive(
            Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
        )]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = IdError;

            fn try_from(value: String) -> Result<Self, IdError> {
                let allowed = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
                let valid = value.len() <= $max
                    && value.starts_with(allowed)
                    && value.chars().all(|c| allowed(c) || $punct.contains(&c));
                if valid {
                    Ok(Self(value))
                } else {
                    Err(IdError {
                        what: $what,
                        value,
                        extra: $extra,
                        max: $max,
                    })
                }
            }
        }

        impl From<$name> for String {
            fn from(id: $name) -> String {
                id.0
            }
        }

        impl std::str::FromStr for $name {
            type Err = IdError;

            fn from_str(s: &str) -> Result<Self, IdError> {
                Self::try_from(s.to_string())
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

id_type!(
    /// Which extension provides a kind, e.g. `wheel.std`.
    ExtensionId,
    "extension",
    63,
    ['.', '-'],
    "'.' or '-'"
);
id_type!(
    /// A node kind within an extension, e.g. `loop`.
    KindId,
    "kind",
    32,
    ['-'],
    "'-'"
);

/// Config of an `extension` node. `extension`, `kind` and `version` are fixed at creation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExtensionConfig {
    pub extension: ExtensionId,
    pub kind: KindId,
    /// Version of this kind's settings, from 1.
    pub version: u32,
    #[serde(default)]
    pub settings: Settings,
}

/// A wire cell a kind uses, from its own node to a node of type `to`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct KindWire {
    pub to: NodeType,
    #[serde(rename = "type")]
    pub wire_type: WireType,
}

/// What an engine advertises about a registered kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NodeKindSpec {
    pub extension: ExtensionId,
    pub kind: KindId,
    pub version: u32,
    pub display_name: String,
    /// JSON Schema for `settings`, for building a form. The engine's own validation is the
    /// authority.
    pub settings_schema: Value,
    #[serde(default)]
    pub actions: Vec<String>,
    /// A subset of the cells the wire matrix allows from an `extension` node.
    #[serde(default)]
    pub wires: Vec<KindWire>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_accept_their_own_punctuation_only() {
        assert!("wheel.std".parse::<ExtensionId>().is_ok());
        assert!("my-loop2".parse::<KindId>().is_ok());
        for bad in ["", "Loop", ".loop", "-loop", "a b", "a/b", "a_b"] {
            assert!(bad.parse::<ExtensionId>().is_err(), "{bad:?}");
            assert!(bad.parse::<KindId>().is_err(), "{bad:?}");
        }
        assert!("a.b".parse::<KindId>().is_err());
    }

    #[test]
    fn ids_are_length_bounded() {
        assert!("a".repeat(63).parse::<ExtensionId>().is_ok());
        assert!("a".repeat(64).parse::<ExtensionId>().is_err());
        assert!("a".repeat(32).parse::<KindId>().is_ok());
        assert!("a".repeat(33).parse::<KindId>().is_err());
    }

    #[test]
    fn a_config_round_trips_and_refuses_unknown_fields() {
        let json = serde_json::json!({
            "extension": "wheel.std", "kind": "loop", "version": 1,
            "settings": { "prompt": "Continue." }
        });
        let config: ExtensionConfig = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(serde_json::to_value(&config).unwrap(), json);

        let mut extra = json;
        extra["other"] = serde_json::json!(1);
        assert!(serde_json::from_value::<ExtensionConfig>(extra).is_err());
    }
}
