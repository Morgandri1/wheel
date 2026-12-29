// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The engine's primitives: its existing implementations, wearing the
//! [`wheel_core`] traits.
//!
//! This is where the redesign meets the code that already runs. Each adapter
//! here is deliberately thin — it does not reimplement anything, it exposes what
//! the engine already does (vault encryption, sqlite tables, the script
//! runner's spawn mechanics, the harness supervisor) through the primitive
//! traits, so a caller can depend on the trait rather than the engine type.
//!
//! The set, and which primitive each satisfies:
//!
//! | adapter | primitive | backs |
//! |---------|-----------|-------|
//! | [`Secrets`] | [`SecretStore`](wheel_core::SecretStore) | `vault` nodes |
//! | [`Databases`] | [`Database`](wheel_core::Database) | `table` nodes |
//! | [`Messages`] | [`Socket`](wheel_core::Socket) | an agent's message queue |
//! | [`EngineCodes`] | [`PacketCodec`](wheel_core::PacketCodec) | the `<AgentPrompt>` envelope |
//!
//! `Messages` is the one that shows the derivation most plainly: the board's
//! "deliver a message to an agent" is a [`Socket`] whose `send` enqueues and
//! whose `recv` is the child's turn loop. That is what the supervisor *is*; it
//! has simply never been named as a socket.

use std::sync::{Arc, Mutex};
use wheel_core::{Extensions, FrozenExtensions, RegistryError};

pub mod agents;
pub mod contexts;
pub mod databases;
pub mod endpoints;
pub mod messages;
pub mod programs;
pub mod secrets;
pub mod stores;

pub use agents::{EngineAgents, HarnessAgent};
pub use contexts::{ContextDoc, ContextDocs};
pub use databases::{Databases, TableDatabase};
pub use endpoints::{AddressOnlyListener, Endpoints, NodeEndpoint};
pub use messages::{AgentMessages, EngineCodes};
pub use programs::{program_for_language, ScriptProgram};
pub use secrets::{Secrets, VaultSecrets};
pub use stores::{ChestStore, Stores};

/// The codec and socket transports the engine carries, registered even when unused: a registry
/// whose contents depend on whether something happened to need them is one a caller cannot reason
/// about. Programs are not here because a `Program` bakes in its source, and a `script` node's
/// source is per-node.
pub(crate) fn standard_extensions(extensions: &mut Extensions) -> Result<(), RegistryError> {
    extensions.register_codec("agent-prompt", Arc::new(EngineCodes))?;
    extensions.register_dialer("tcp", Arc::new(DialerFor::tcp()))?;
    extensions.register_dialer("unix", Arc::new(DialerFor::unix()))?;
    Ok(())
}

/// Everything the engine exposes through the primitive traits, resolved over
/// the board and the engine's own connections.
///
/// One struct so a caller (a route, a test, an embedder) obtains all the
/// primitive-facing views from a single place, and so boot constructs them
/// once. Every field is a trait-object factory: nothing here names a concrete
/// implementation a caller then has to know.
#[derive(Clone)]
pub struct EngineComponents {
    pub databases: Arc<Databases>,
    pub secrets: Arc<Secrets>,
    pub contexts: Arc<ContextDocs>,
    pub stores: Arc<Stores>,
    pub endpoints: Arc<Endpoints>,
    /// The extension registry: every codec, socket dialer and listener this
    /// build carries, looked up by name rather than reached for as a concrete
    /// type. This is the "engine runs on extensions" seam.
    pub extensions: FrozenExtensions,
}

impl EngineComponents {
    /// Build every component from the engine's live connections. `listener` is
    /// the engine's endpoint listener, supplied by the caller because binding
    /// it is `serve_on`'s job.
    pub fn new(
        conn: Arc<Mutex<rusqlite::Connection>>,
        cfg: &crate::config::Config,
        vault_key: Option<crate::vault::VaultKey>,
        listener: Arc<dyn wheel_core::SocketListener>,
        extensions: FrozenExtensions,
    ) -> Self {
        Self {
            databases: Arc::new(Databases::new(conn.clone(), cfg.db_path())),
            secrets: Arc::new(Secrets::new(conn.clone(), vault_key)),
            contexts: Arc::new(ContextDocs::new(conn.clone())),
            stores: Arc::new(Stores::new(conn.clone(), cfg.chest_dir())),
            endpoints: Arc::new(Endpoints::new(conn, listener)),
            extensions,
        }
    }

    /// The built-in script languages, and any an extension registered.
    fn programs(&self) -> Vec<String> {
        let mut languages = program_languages();
        for name in self.extensions.program_names() {
            if let Some(program) = self.extensions.program(&name) {
                let language = program.language().to_string();
                if !languages.contains(&language) {
                    languages.push(language);
                }
            }
        }
        languages
    }

    /// The primitive names this build carries, for discovery.
    pub fn summary(&self) -> PrimitiveSummary {
        PrimitiveSummary {
            agents: EngineAgents::available()
                .iter()
                .map(|s| s.to_string())
                .collect(),
            programs: self.programs(),
            codecs: self.extensions.codec_names(),
            dialers: vec!["tcp".into(), "unix".into()],
            databases: self.databases.all().len(),
            secrets: self.secrets.all().len(),
            contexts: self.contexts.all().len(),
            stores: self.stores.all().len(),
            endpoints: self.endpoints.all().len(),
        }
    }
}

/// What a build carries, as `GET /v1/primitives` renders it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PrimitiveSummary {
    pub agents: Vec<String>,
    pub programs: Vec<String>,
    pub codecs: Vec<String>,
    pub dialers: Vec<String>,
    pub databases: usize,
    pub secrets: usize,
    pub contexts: usize,
    pub stores: usize,
    pub endpoints: usize,
}

/// A named socket dialer, so the registry's contents are values rather than
/// ad-hoc closures at each call site.
enum DialerFor {
    Tcp(wheel_std_extensions::adapters::socket::TcpDialer),
    Unix(wheel_std_extensions::adapters::socket::UnixDialer),
}

impl DialerFor {
    fn tcp() -> Self {
        DialerFor::Tcp(Default::default())
    }
    fn unix() -> Self {
        DialerFor::Unix(Default::default())
    }
}

impl wheel_core::SocketDialer for DialerFor {
    fn kind(&self) -> &str {
        match self {
            DialerFor::Tcp(d) => wheel_core::SocketDialer::kind(d),
            DialerFor::Unix(d) => wheel_core::SocketDialer::kind(d),
        }
    }

    fn dial<'a>(
        &'a self,
        to: &'a wheel_core::Address,
    ) -> wheel_core::BoxFuture<'a, Result<Box<dyn wheel_core::Socket>, wheel_core::SocketError>>
    {
        match self {
            DialerFor::Tcp(d) => wheel_core::SocketDialer::dial(d, to),
            DialerFor::Unix(d) => wheel_core::SocketDialer::dial(d, to),
        }
    }
}

/// The script languages this build can run, for discovery.
fn program_languages() -> Vec<String> {
    ["python", "js", "ts"]
        .into_iter()
        .filter(|l| program_for_language(l).is_some())
        .map(String::from)
        .collect()
}
