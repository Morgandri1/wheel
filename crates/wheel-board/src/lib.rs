// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! # wheel-board
//!
//! The Wheel board domain model. **This crate is the source of truth for the
//! board's shapes**: the engine, the API, the CLI and the host all depend on it,
//! and the web UI consumes the JSON Schema exported from it
//! (`cargo run -p wheel-board --bin export-schema`).
//!
//! It sits directly above [`wheel_core`], which holds the primitives (Agent,
//! Socket, Packet, Program) and the two scalars every layer agrees on
//! ([`Timestamp`] and [`sha256_hex`]). Everything here is a *board* concept: a
//! node, a wire, a message, an event. Nothing here is a primitive.
//!
//! Everything in this crate is pure data + pure functions — no I/O, no async, no
//! database, so it stays cheap to depend on and exhaustively testable.
//!
//! The shapes are fixed by `docs/ARCHITECTURE.md` §3/§4/§4b. If you change a
//! JSON shape here you must regenerate `docs/schema/` in the same commit and
//! tell PM, because Web regenerates its TypeScript types from it.

pub mod client_ip;
pub mod engine;
pub mod env_names;
pub mod event;
pub mod extension;
pub mod host;
pub mod identity_mask;
pub mod message;
pub mod name;
pub mod node;
pub mod preamble;
pub mod proxy_path;
pub mod spawn;
pub mod state;
pub mod tool;
pub mod update;
pub mod validate;
pub mod wire;

/// The two canonical scalars live in `wheel-core` now — the lowest crate owns
/// what every layer must agree on byte-for-byte. Re-exported so a caller that
/// already depends on `wheel-board` does not also have to name `wheel-core`.
pub use wheel_core::{sha256, sha256_hex, Timestamp};

pub use engine::EngineInfo;
pub use env_names::{reserved_env_name, valid_env_name, ReservedRule, RESERVED_ENV_RULES};
pub use event::{Event, LogLine, LogStream, WireDenial, LAGGED_HINT};
pub use extension::{
    ExtensionConfig, ExtensionId, IdError, KindId, KindWire, NodeKindSpec, Settings,
    MAX_EXTENSION_SETTINGS_BYTES,
};
pub use host::{
    Capabilities, ErrorBody, ErrorDetail, HostHealth, SandboxInfo, SandboxUpsert, UidIsolation,
    ENV_ALLOW_SHARED_UID, SHARED_UID_WARNING,
};
pub use identity_mask::mask_identifier;
pub use message::{
    escape_envelope_body, escape_tool_output_marker, map_json_strings, map_json_strings_and_keys,
    wrap_tool_output, Message, MessagePacket, MessageReceipt, MessageSender, MessageState,
    DEFAULT_AWAIT_SECS, MAX_AWAIT_SECS, MAX_MESSAGE_BODY, TOOL_OUTPUT_TAG,
};
pub use name::{
    validate_name, validate_table_name, Ident, NameError, NodeName, NAME_MAX_LEN, RESERVED_NAMES,
};
pub use node::{
    AgentConfig, Budget, ChestConfig, Column, ColumnType, CtxConfig, EndpointAuth, EndpointConfig,
    GitSource, Harness, HttpMethod, McpConfig, McpTransport, Node, NodeConfig, NodeType, Position,
    ResponseMode, ScriptConfig, ScriptLanguage, TableConfig, VaultConfig, Workspace,
    DEFAULT_IDLE_TIMEOUT_SECS, DEFAULT_SCRIPT_TIMEOUT_SECS,
};
pub use preamble::{compose_system_prompt, orchestration_block, PreambleInput, WireLine};
pub use spawn::{ListenAddr, ListenAddrError};
pub use state::{
    is_credential_key, AgentState, AgentStatus, AuthBegin, AuthMode, AuthStatus, BudgetStatus,
    CredentialKind, NodeState, NodeWithState, QuotaWindow, SkipReason, SkippedEnv, Spend,
    CLAUDE_OAUTH_SESSION, CREDENTIAL_KEYS,
};
pub use tool::{
    embedded_ipv4, host_is_denied, ip_is_denied, Fill, FillMode, ParamLocation, ToolConfig,
    ToolFormat, ToolKind, ToolMethod, ToolOperation, ToolParam, ToolSource,
};
pub use update::{BlockReason, Component, Sha, UpdateNotice, UpdateState, UPDATE_HEADER};
pub use validate::{
    normalize_chest_key, url_host, url_host_port, validate_config, validate_config_with,
    validate_endpoint_path, ConfigError,
};
pub use wire::{
    allowed_wires, check_inject, check_wire, wire_allowed, InjectChange, InjectKey, Wire,
    WireError, WireSpec, WireType,
};

/// The implicit primary-key column every `table` node has, in addition to its
/// configured columns (ARCHITECTURE.md §3: "Table nodes therefore always have
/// an implicit primary key column `key TEXT`").
///
/// `wheel write <table>/<row>` upserts by this key. User configs may not
/// declare a column with this name — [`validate::validate_config`] rejects it.
pub const TABLE_KEY_COLUMN: &str = "key";

/// Engine control-plane port in `docker` sandbox mode. In `process` mode the
/// engine listens on a unix socket instead and this is unused.
pub const ENGINE_PORT: u16 = 7000;

/// Host API port (private network only).
pub const HOST_PORT: u16 = 7100;

/// Exit code the `wheel` CLI returns when a call is denied because the caller's
/// node has no wire granting it. Mirrors `yoke`, which agents already know.
pub const EXIT_WIRE_DENIED: i32 = 3;

/// Exit code for "the node you named does not exist".
pub const EXIT_NOT_FOUND: i32 = 4;

// ---------------------------------------------------------------------------
// Limits (ARCHITECTURE.md §3c#6). Documented in PROTOCOL.md and enforced by
// the CLI/MCP tools *before* sending, so callers get a clear error instead of
// discovering a limit by failing. The engine re-checks: never trust the child.
// ---------------------------------------------------------------------------

/// Max `ctx` markdown / table row value.
pub const MAX_VALUE_BYTES: usize = 1024 * 1024;

/// Max chest blob.
pub const MAX_BLOB_BYTES: usize = 50 * 1024 * 1024;

/// Max bytes captured from a script run's stdout/stderr.
pub const MAX_SCRIPT_OUTPUT_BYTES: usize = 1024 * 1024;
