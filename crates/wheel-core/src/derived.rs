// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The derived elements, available when Wheel's features include `full`.
//!
//! Each of these is derived from the four primitives, and this module is where
//! that derivation is made explicit rather than asserted:
//!
//! | derived element | primitive(s) it is built from                       |
//! |-----------------|-----------------------------------------------------|
//! | [`Script`]      | a [`Program`](crate::Program) plus authored identity |
//! | [`Endpoint`]    | a [`SocketListener`](crate::SocketListener) plus an address |
//! | [`Database`]    | a [`Packet`](crate::Packet) store with a live connector |
//! | [`SecretStore`] | a [`Packet`](crate::Packet) store whose values cannot leave except into a named context |
//! | [`Context`]     | a [`Packet`](crate::Packet) fed into an [`Agent`](crate::Agent) |
//! | [`Store`]       | a [`Packet`](crate::Packet) store, indexed |
//!
//! They are facades, not a second layer of machinery: each trait's methods are
//! phrased in terms of a primitive (a `Program`, a `Socket`, a `Packet`), so a
//! deployment that supplies a new primitive automatically supplies every
//! derived element built on it.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Address, BoxFuture, EncodedPacket};

// ---------------------------------------------------------------------------
// Script — authored code that can be fed to a compiler or interpreter
// ---------------------------------------------------------------------------

/// Static, authored code that can be fed into a compiler or interpreter for
/// execution.
///
/// A `Script` is a [`Program`](crate::Program) with identity: it has a name and
/// a language, and it is authored (it does not change between runs). The
/// execution itself is the `Program`'s — a `Script` is the durable *thing* a
/// board node points at.
pub trait Script: Send + Sync {
    fn name(&self) -> &str;
    fn language(&self) -> &str;
    fn source(&self) -> &str;

    /// The program that runs this language, taken from the registry rather than
    /// hardcoded, so a deployment that registers a different interpreter gets
    /// it without editing a caller.
    fn program(&self) -> std::sync::Arc<dyn crate::Program>;

    /// Run it now.
    fn run<'a>(
        &'a self,
        args: Vec<String>,
    ) -> BoxFuture<'a, Result<crate::ProgramOutcome, crate::ProgramError>> {
        Box::pin(async move {
            self.program()
                .run(crate::ProgramInput::with_args(args))
                .await
        })
    }
}

// ---------------------------------------------------------------------------
// Endpoint — a way for the machine to listen to the outside
// ---------------------------------------------------------------------------

/// An inbound request, as the endpoint's own packet.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EndpointRequest {
    pub method: String,
    pub path: String,
    #[serde(default)]
    pub headers: std::collections::BTreeMap<String, String>,
    /// The body, as the packet it is. `None` for a bodyless request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packet: Option<EncodedPacket>,
}

/// What an endpoint says back.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EndpointResponse {
    pub status: u16,
    #[serde(default)]
    pub headers: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub body: Vec<u8>,
}

impl EndpointResponse {
    pub fn accepted() -> Self {
        Self {
            status: 202,
            headers: std::collections::BTreeMap::new(),
            body: br#"{"accepted":true}"#.to_vec(),
        }
    }
}

/// A way for the machine to listen to the outside.
///
/// Derived from a [`SocketListener`](crate::SocketListener): the listener is the
/// transport, and the endpoint is the *policy* on top of it — which method,
/// which path, whether it is public or authenticated. That separation is what
/// lets the same listener serve many endpoints.
pub trait Endpoint: Send + Sync {
    fn name(&self) -> &str;
    fn method(&self) -> &str;
    fn path(&self) -> &str;

    /// The socket this endpoint is reachable on.
    fn listener(&self) -> std::sync::Arc<dyn crate::SocketListener>;

    /// Answer a request. The endpoint owns its own authentication decision,
    /// because only it knows what "authenticated" means for it.
    fn handle<'a>(
        &'a self,
        request: EndpointRequest,
    ) -> BoxFuture<'a, Result<EndpointResponse, EndpointError>>;
}

#[derive(Debug, thiserror::Error)]
pub enum EndpointError {
    #[error("the {endpoint} endpoint refused the request: {reason}")]
    Refused { endpoint: String, reason: String },
    #[error("the {endpoint} endpoint is misconfigured: {reason}")]
    Misconfigured { endpoint: String, reason: String },
}

// ---------------------------------------------------------------------------
// Database — a static database with a running connector
// ---------------------------------------------------------------------------

/// One row, as a JSON object keyed by column name.
pub type Row = serde_json::Map<String, Value>;

/// What a query returned: the column names and the rows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Row>,
}

/// A static database with a running connector.
///
/// "Static" means the schema is authored (it does not change under the
/// connector) and "running connector" means there is a live handle to query it
/// — this is not a dump. The connector speaks rows, not sqlite: a
/// [Packet](crate::Packet)-shaped [`Row`] is the interface, so a deployment can
/// back it with sqlite, Postgres or something else without a caller knowing.
pub trait Database: Send + Sync {
    fn name(&self) -> &str;
    fn columns(&self) -> Vec<String>;

    fn query<'a>(&'a self, sql: &'a str) -> BoxFuture<'a, Result<QueryResult, QueryError>>;

    fn upsert<'a>(&'a self, key: &'a str, row: Row) -> BoxFuture<'a, Result<(), QueryError>>;
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<Row>, QueryError>>;
    fn delete<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<bool, QueryError>>;
    fn count(&self) -> BoxFuture<'_, Result<u64, QueryError>>;
}

#[derive(Debug, thiserror::Error)]
pub enum QueryError {
    #[error("the {database} database rejected the query: {reason}")]
    Rejected { database: String, reason: String },
    #[error("the {database} database could not be reached: {reason}")]
    Unreachable { database: String, reason: String },
}

// ---------------------------------------------------------------------------
// Secrets — encrypted values that can only leave the device in certain contexts
// ---------------------------------------------------------------------------

/// A secret's value, plus when it stops working. The value is a
/// [`SecretValue`] rather than a `String` so that "a secret reached a place it
/// should not have" is a type error to write, not a review note to catch.
#[derive(Clone)]
pub struct SecretValue(String);

impl std::fmt::Debug for SecretValue {
    /// Never renders the value, so a `{:?}` on a struct holding a secret — a
    /// panic, a log line, a `#[derive(Debug)]` two layers up — prints
    /// `SecretValue("«secret»")` rather than the secret.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretValue(\"«secret»\")")
    }
}

impl SecretValue {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The raw value. Named `expose` deliberately: every call site that reaches
    /// for it reads as a decision to let a secret out, which is exactly the
    /// moment that deserves attention.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Consume into the raw string.
    pub fn into_exposed(self) -> String {
        self.0
    }
}

impl std::fmt::Display for SecretValue {
    /// Never renders the value. A `{}` on a secret in a log line, a panic
    /// message or a formatted error prints `«secret»`, not the secret.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("«secret»")
    }
}

/// Where a secret is allowed to go.
///
/// A secret can leave the device only in certain contexts, and an agent read is
/// explicitly one of the contexts that is *not* allowed. The enum is the list
/// of what is, so adding a destination is a deliberate act rather than a
/// forgotten check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretContext {
    /// Exported into a child process's environment at spawn. The one context
    /// the board uses today, and the reason a secret can be "read" by an agent
    /// without an agent ever reading it: the value is placed in the child's
    /// environment by the engine, and the agent never sees a `get`.
    SpawnEnv,
    /// Presented to compare against an inbound request (a bearer token). The
    /// value is used for an equality check and never handed to the caller.
    InboundAuth,
    /// Written into a credential file the engine creates for a child.
    CredentialFile,
    /// The operator, explicitly, through an authenticated control-plane route.
    /// Off by default: a deployment opts in, because a UI that can display a
    /// secret is a UI that can leak one.
    Operator,
}

/// Encrypted values that can only leave the device in certain contexts.
///
/// The signature is the design: [`reveal`](SecretStore::reveal) *requires* a
/// [`SecretContext`] that permits release, so there is no method that returns a
/// value with no context — an agent read is unrepresentable rather than merely
/// forbidden by convention.
pub trait SecretStore: Send + Sync {
    fn name(&self) -> &str;

    /// Key NAMES only. This is what a board may show, and it is the whole
    /// reason `reveal` takes a context: listing is safe, revealing is not.
    fn keys<'a>(&'a self) -> BoxFuture<'a, Result<Vec<String>, SecretError>>;

    fn put<'a>(&'a self, key: &'a str, value: &'a str) -> BoxFuture<'a, Result<(), SecretError>>;

    fn delete<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<bool, SecretError>>;

    /// Release a value, but only into `context`. A context the store does not
    /// permit returns [`SecretError::ContextForbidden`] rather than the value —
    /// fail closed, and say why.
    fn reveal<'a>(
        &'a self,
        key: &'a str,
        context: SecretContext,
    ) -> BoxFuture<'a, Result<Option<SecretValue>, SecretError>>;

    /// When the stored value stops working, if the store knows. `None` covers
    /// both durable and unknown, which are different facts a caller reports as
    /// unknown rather than as safe (`vault::expiry_of`'s rule).
    fn expiry<'a>(
        &'a self,
        key: &'a str,
    ) -> BoxFuture<'a, Result<Option<crate::Timestamp>, SecretError>>;
}

#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error("the {store} store will not release a secret into {context:?}")]
    ContextForbidden {
        store: String,
        context: SecretContext,
    },
    #[error("no secret is stored at {key} in {store}")]
    NoSuchKey { store: String, key: String },
    #[error("the {store} store could not decrypt {key}: wrong key, or tampered")]
    Undecryptable { store: String, key: String },
    #[error("the {store} store has no usable key on this deployment: {reason}")]
    NoKey { store: String, reason: String },
}

// ---------------------------------------------------------------------------
// Context — static markdown fed into agents
// ---------------------------------------------------------------------------

/// Static markdown fed into agents.
///
/// Derived from a [`Packet`](crate::Packet) carrying markdown and an
/// [`Agent`](crate::Agent) that receives it: the context is a packet whose
/// destination is a model's prompt rather than a node's inbox. "Static" means
/// authored — it does not change between injections, which is what makes it
/// safe to splice into a preamble.
pub trait Context: Send + Sync {
    fn name(&self) -> &str;

    /// The markdown.
    fn markdown(&self) -> &str;

    /// The context as a packet, addressed to the agent it is bound for. This is
    /// the derivation made literal: a context is a packet, so it can be wired
    /// to anything a packet can.
    fn packet(&self, to: Address) -> EncodedPacket {
        EncodedPacket::new(
            Some(Address::new("context", self.name())),
            to,
            self.markdown().as_bytes().to_vec(),
        )
    }

    /// The preamble block this context contributes when injected before an
    /// agent's own system prompt. Defaults to a fenced block named after the
    /// context, so the model can tell where the injected text starts and ends.
    fn inject(&self) -> String {
        format!("## Context: {}\n\n{}", self.name(), self.markdown())
    }
}

// ---------------------------------------------------------------------------
// Stores — a static, indexed blob store and retrieval
// ---------------------------------------------------------------------------

/// One stored blob's metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoreEntry {
    pub key: String,
    pub bytes: u64,
    pub modified_at: crate::Timestamp,
}

/// A static, indexed blob store and retrieval.
///
/// "Static" here means content-addressed-ish: the store is a place things sit,
/// indexed by key, not a database you query. Derived from a
/// [`Packet`](crate::Packet): what it stores is packets, and what it returns is
/// packets, so a blob and a board message are the same kind of thing to it.
pub trait Store: Send + Sync {
    fn name(&self) -> &str;

    fn put<'a>(
        &'a self,
        key: &'a str,
        packet: EncodedPacket,
    ) -> BoxFuture<'a, Result<StoreEntry, StoreError>>;

    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<EncodedPacket>, StoreError>>;

    fn delete<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<bool, StoreError>>;

    fn list<'a>(&'a self) -> BoxFuture<'a, Result<Vec<StoreEntry>, StoreError>>;
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("the {store} store is over its size limit: {reason}")]
    TooLarge { store: String, reason: String },
    #[error("the {store} store could not be reached: {reason}")]
    Unreachable { store: String, reason: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_never_renders_its_value() {
        let s = SecretValue::new("sk-ant-super-secret");
        assert_eq!(format!("{s}"), "«secret»");
        assert_eq!(format!("{s:?}"), "SecretValue(\"«secret»\")");
        // The value is reachable only through a name that reads as a decision.
        assert_eq!(s.expose(), "sk-ant-super-secret");
        assert_eq!(s.into_exposed(), "sk-ant-super-secret");
    }

    /// A secret formatted into a larger string must not leak, which is the case
    /// a plain `Display` on a wrapper would get wrong.
    #[test]
    fn a_secret_formatted_into_a_log_line_stays_hidden() {
        let s = SecretValue::new("hunter2");
        let line = format!("running with token {} now", s);
        assert!(!line.contains("hunter2"), "{line}");
        assert!(line.contains("«secret»"), "{line}");
    }

    #[test]
    fn a_context_is_a_packet_addressed_to_its_recipient() {
        struct Doc;
        impl Context for Doc {
            fn name(&self) -> &str {
                "notes"
            }
            fn markdown(&self) -> &str {
                "# hello"
            }
        }
        let to = Address::node(uuid::Uuid::new_v4());
        let packet = Doc.packet(to.clone());
        assert_eq!(packet.to, to);
        assert_eq!(packet.bytes, b"# hello");
        assert_eq!(packet.from.as_ref().unwrap().kind(), "context");
        assert!(packet.is_intact());
        assert_eq!(Doc.inject(), "## Context: notes\n\n# hello");
    }

    #[test]
    fn an_accepted_response_is_a_202() {
        let r = EndpointResponse::accepted();
        assert_eq!(r.status, 202);
        assert!(String::from_utf8(r.body).unwrap().contains("accepted"));
    }

    /// Every derived trait is object-safe, which is the whole point: a caller
    /// holds `Arc<dyn Script>` and friends, not a concrete type.
    #[test]
    fn every_derived_trait_is_object_safe() {
        fn _assert_object_safe(
            _: Option<&dyn Script>,
            _: Option<&dyn Endpoint>,
            _: Option<&dyn Database>,
            _: Option<&dyn SecretStore>,
            _: Option<&dyn Context>,
            _: Option<&dyn Store>,
        ) {
        }
    }

    #[test]
    fn a_secret_value_can_be_constructed_and_exposed_only_deliberately() {
        let s = SecretValue::new("v");
        assert_eq!(s.expose(), "v");
        assert_eq!(s.into_exposed(), "v");
    }

    #[test]
    fn the_secret_contexts_are_distinct() {
        assert_ne!(SecretContext::SpawnEnv, SecretContext::Operator);
        assert_ne!(SecretContext::InboundAuth, SecretContext::CredentialFile);
    }
}
