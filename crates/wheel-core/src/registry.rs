// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The extension registry: the one place every primitive implementation is
//! collected, so "anything that can take a trait object, should".
//!
//! Before this, the engine reached for a concrete type at each call site —
//! `Arc::new(ClaudeDriver)` in the supervisor, `ClaudeDriver` again in the
//! builder, `python3`/`node` hardcoded in the script runner. Each of those is
//! a place a second implementation cannot land without editing the caller. An
//! [`Extensions`] registry inverts that: an implementation is *registered*, and
//! a caller looks one up by name (or takes the default) through a trait object.
//!
//! ## Compile-time, not `dlopen`
//!
//! Registrations happen in code at boot (`Extensions::builder().agent(...)`)
//! rather than by loading a `.so` at runtime. That is a deliberate first step:
//! it makes the seams real and exercised without committing to an ABI, and
//! because every lookup already goes through `Arc<dyn Trait>`, adding a dynamic
//! loader later changes only how a registration is produced, not how it is
//! consumed.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::{
    agent::Agent,
    packet::{PacketCodec, VecCodec},
    program::Program,
    socket::{SocketDialer, SocketListener},
};

/// Every extension the engine knows about.
///
/// Cloned freely (it is a set of `Arc`s), so a handler can hold one without
/// copying any implementation.
#[derive(Clone, Default)]
pub struct Extensions {
    agents: BTreeMap<String, Arc<dyn Agent>>,
    programs: BTreeMap<String, Arc<dyn Program>>,
    codecs: BTreeMap<String, Arc<dyn PacketCodec>>,
    listeners: BTreeMap<String, Arc<dyn SocketListener>>,
    dialers: BTreeMap<String, Arc<dyn SocketDialer>>,
    /// Which registered agent a caller gets when it does not name one.
    default_agent: Option<String>,
    /// The same for programs.
    default_program: Option<String>,
}

impl Extensions {
    /// A registry with the always-available defaults: the identity codec.
    /// Nothing else is bundled here — an HTTP agent or a process program is
    /// registered by whoever can actually provide its dependency, so a build
    /// without them is a build that never mentions them.
    pub fn new() -> Self {
        let mut ex = Self::default();
        ex.codecs
            .insert("vec".into(), Arc::new(VecCodec) as Arc<dyn PacketCodec>);
        ex
    }

    pub fn builder() -> ExtensionsBuilder {
        ExtensionsBuilder { ext: Self::new() }
    }

    // --- registration ------------------------------------------------------

    /// Register an agent under `name`. First registration of a name wins, so a
    /// deployment's own implementation is not silently overwritten by a bundled
    /// one registered later; the builder's call order controls this.
    pub fn register_agent(&mut self, name: impl Into<String>, agent: Arc<dyn Agent>) -> &mut Self {
        let name = name.into();
        if self.default_agent.is_none() {
            self.default_agent = Some(name.clone());
        }
        self.agents.entry(name).or_insert(agent);
        self
    }

    pub fn register_program(
        &mut self,
        name: impl Into<String>,
        program: Arc<dyn Program>,
    ) -> &mut Self {
        let name = name.into();
        if self.default_program.is_none() {
            self.default_program = Some(name.clone());
        }
        self.programs.entry(name).or_insert(program);
        self
    }

    pub fn register_codec(
        &mut self,
        name: impl Into<String>,
        codec: Arc<dyn PacketCodec>,
    ) -> &mut Self {
        self.codecs.entry(name.into()).or_insert(codec);
        self
    }

    pub fn register_listener(
        &mut self,
        name: impl Into<String>,
        listener: Arc<dyn SocketListener>,
    ) -> &mut Self {
        self.listeners.entry(name.into()).or_insert(listener);
        self
    }

    pub fn register_dialer(
        &mut self,
        name: impl Into<String>,
        dialer: Arc<dyn SocketDialer>,
    ) -> &mut Self {
        self.dialers.entry(name.into()).or_insert(dialer);
        self
    }

    // --- lookup ------------------------------------------------------------

    /// The agent registered under `name`, or `None`.
    pub fn agent(&self, name: &str) -> Option<Arc<dyn Agent>> {
        self.agents.get(name).cloned()
    }

    /// The default agent — the one a caller gets when it does not name one.
    pub fn default_agent(&self) -> Option<Arc<dyn Agent>> {
        self.default_agent.as_deref().and_then(|n| self.agent(n))
    }

    /// The agent whose [`source().kind`](AgentSource::kind) is `kind`, choosing
    /// the default if several match. This is how a node that declares
    /// `harness: openai` finds an implementation without the caller naming one.
    pub fn agent_for_source_kind(&self, kind: &str) -> Option<Arc<dyn Agent>> {
        if let Some(agent) = self.agents.values().find(|a| a.source().kind == kind) {
            return Some(agent.clone());
        }
        self.default_agent()
    }

    pub fn program(&self, name: &str) -> Option<Arc<dyn Program>> {
        self.programs.get(name).cloned()
    }

    pub fn default_program(&self) -> Option<Arc<dyn Program>> {
        self.default_program
            .as_deref()
            .and_then(|n| self.program(n))
    }

    /// The program that runs `language`, if one is registered. This is what the
    /// script runner asks instead of matching on `python3`/`node` itself.
    pub fn program_for_language(&self, language: &str) -> Option<Arc<dyn Program>> {
        self.programs
            .values()
            .find(|p| p.language() == language)
            .cloned()
    }

    pub fn codec(&self, name: &str) -> Option<Arc<dyn PacketCodec>> {
        self.codecs.get(name).cloned()
    }

    pub fn default_codec(&self) -> Arc<dyn PacketCodec> {
        self.codec("vec")
            .unwrap_or_else(|| Arc::new(VecCodec) as Arc<dyn PacketCodec>)
    }

    pub fn listener(&self, name: &str) -> Option<Arc<dyn SocketListener>> {
        self.listeners.get(name).cloned()
    }

    pub fn dialer(&self, name: &str) -> Option<Arc<dyn SocketDialer>> {
        self.dialers.get(name).cloned()
    }

    /// Names registered, by category. For `GET /v1/engine` capability
    /// reporting, so an operator can see what a build actually carries.
    pub fn agent_names(&self) -> Vec<String> {
        self.agents.keys().cloned().collect()
    }

    pub fn program_names(&self) -> Vec<String> {
        self.programs.keys().cloned().collect()
    }

    pub fn codec_names(&self) -> Vec<String> {
        self.codecs.keys().cloned().collect()
    }
}

impl std::fmt::Debug for Extensions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Extensions")
            .field("agents", &self.agent_names())
            .field("programs", &self.program_names())
            .field("codecs", &self.codec_names())
            .field("listeners", &self.listeners.keys().collect::<Vec<_>>())
            .field("dialers", &self.dialers.keys().collect::<Vec<_>>())
            .field("default_agent", &self.default_agent)
            .field("default_program", &self.default_program)
            .finish()
    }
}

/// Fluent registration, so boot reads as a list of what a build carries.
pub struct ExtensionsBuilder {
    ext: Extensions,
}

impl ExtensionsBuilder {
    pub fn agent(mut self, name: impl Into<String>, agent: Arc<dyn Agent>) -> Self {
        self.ext.register_agent(name, agent);
        self
    }

    pub fn program(mut self, name: impl Into<String>, program: Arc<dyn Program>) -> Self {
        self.ext.register_program(name, program);
        self
    }

    pub fn codec(mut self, name: impl Into<String>, codec: Arc<dyn PacketCodec>) -> Self {
        self.ext.register_codec(name, codec);
        self
    }

    pub fn listener(mut self, name: impl Into<String>, listener: Arc<dyn SocketListener>) -> Self {
        self.ext.register_listener(name, listener);
        self
    }

    pub fn dialer(mut self, name: impl Into<String>, dialer: Arc<dyn SocketDialer>) -> Self {
        self.ext.register_dialer(name, dialer);
        self
    }

    pub fn build(self) -> Extensions {
        self.ext
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AgentError, AgentEvent, AgentSession, AgentSource, AgentTurn};
    use crate::{BoxFuture, EncodedPacket};

    /// A minimal agent, enough to prove registration and lookup work.
    struct MockAgent {
        source: AgentSource,
    }

    impl Agent for MockAgent {
        fn source(&self) -> &AgentSource {
            &self.source
        }
        fn open<'a>(
            &'a self,
            _resume: Option<&'a str>,
        ) -> BoxFuture<'a, Result<Box<dyn AgentSession>, AgentError>> {
            Box::pin(async {
                Err(AgentError::Closed {
                    reason: "mock".into(),
                })
            })
        }
    }

    fn mock(kind: &str) -> Arc<dyn Agent> {
        Arc::new(MockAgent {
            source: AgentSource {
                kind: kind.into(),
                endpoint: String::new(),
                model: None,
                options: serde_json::Map::new(),
            },
        })
    }

    #[test]
    fn a_registered_agent_is_found_by_name_and_is_the_default() {
        let ex = Extensions::builder().agent("one", mock("openai")).build();
        assert!(ex.agent("one").is_some());
        assert!(ex.agent("two").is_none());
        assert!(
            ex.default_agent().is_some(),
            "first registered becomes default"
        );
        assert_eq!(ex.agent_names(), vec!["one".to_string()]);
    }

    /// A node that names a source kind finds its implementation without the
    /// caller naming a registration — and falls back to the default when the
    /// kind is unknown, rather than returning nothing.
    #[test]
    fn an_agent_is_found_by_its_source_kind_with_a_default_fallback() {
        let ex = Extensions::builder()
            .agent("claude", mock("claude-cli"))
            .agent("gpt", mock("openai"))
            .build();
        assert_eq!(
            ex.agent_for_source_kind("openai").unwrap().source().kind,
            "openai"
        );
        assert_eq!(
            ex.agent_for_source_kind("claude-cli")
                .unwrap()
                .source()
                .kind,
            "claude-cli"
        );
        // Unknown kind: the default, not `None`.
        assert_eq!(
            ex.agent_for_source_kind("something-else")
                .unwrap()
                .source()
                .kind,
            "claude-cli",
            "an unknown kind must fall back to the default agent"
        );
    }

    /// First registration of a name wins, so a bundled default cannot clobber a
    /// deployment's own implementation registered under the same name.
    #[test]
    fn registering_the_same_name_twice_keeps_the_first() {
        let ex = Extensions::builder()
            .agent("a", mock("first"))
            .agent("a", mock("second"))
            .build();
        assert_eq!(ex.agent("a").unwrap().source().kind, "first");
    }

    #[test]
    fn the_identity_codec_is_present_in_every_registry() {
        let ex = Extensions::new();
        assert!(ex.codec("vec").is_some());
        assert!(ex.codec("json").is_none());
        // `default_codec` never returns nothing.
        assert_eq!(ex.default_codec().name(), "vec");
        let _: EncodedPacket = ex
            .default_codec()
            .encode(&EncodedPacket::new(
                None,
                crate::Address::new("t", "x"),
                b"z".to_vec(),
            ))
            .unwrap();
    }

    #[test]
    fn extensions_clone_without_copying_an_implementation() {
        let ex = Extensions::builder().agent("a", mock("openai")).build();
        let clone = ex.clone();
        assert_eq!(clone.agent_names(), ex.agent_names());
        assert!(Arc::ptr_eq(
            &ex.agent("a").unwrap(),
            &clone.agent("a").unwrap()
        ));
    }

    #[test]
    fn a_debug_render_lists_what_the_registry_holds() {
        let ex = Extensions::builder().agent("a", mock("openai")).build();
        let rendered = format!("{ex:?}");
        assert!(rendered.contains("a"), "{rendered}");
        assert!(rendered.contains("vec"), "{rendered}");
    }

    #[test]
    fn agent_turn_helpers_set_the_role_and_tool_id() {
        assert_eq!(AgentTurn::user("hi").role, "user");
        assert_eq!(AgentTurn::system("s").role, "system");
        let t = AgentTurn::tool("call-1", "ok");
        assert_eq!(t.role, "tool");
        assert_eq!(t.tool_call_id.as_deref(), Some("call-1"));
        let _ = AgentEvent::Unknown { raw: String::new() };
    }

    /// A program registered under a name and a language, for the lookup tests.
    struct MockProgram {
        language: String,
    }

    impl crate::Program for MockProgram {
        fn language(&self) -> &str {
            &self.language
        }
        fn source(&self) -> Option<&crate::ProgramSource> {
            None
        }
        fn run<'a>(
            &'a self,
            _input: crate::ProgramInput,
        ) -> BoxFuture<'a, Result<crate::ProgramOutcome, crate::ProgramError>> {
            Box::pin(async { Ok(crate::ProgramOutcome::success("")) })
        }
    }

    #[test]
    fn a_program_is_found_by_name_and_by_language() {
        let ex = Extensions::builder()
            .program(
                "py",
                Arc::new(MockProgram {
                    language: "python".into(),
                }),
            )
            .program(
                "js",
                Arc::new(MockProgram {
                    language: "js".into(),
                }),
            )
            .build();
        assert_eq!(ex.program_names(), vec!["js".to_string(), "py".to_string()]);
        assert!(ex.program("py").is_some());
        assert!(ex.program("ruby").is_none());
        assert_eq!(ex.program_for_language("js").unwrap().language(), "js");
        assert!(ex.program_for_language("ruby").is_none());
        // The first registered becomes the default.
        assert!(ex.default_program().is_some());
    }

    #[test]
    fn a_deployment_registers_its_own_listeners_and_dialers() {
        // A dialer needs no live socket to be registered — the registry holds
        // it, the caller dials through it. The implementation is a local mock
        // rather than the bundled TCP one: this test is about the REGISTRY's
        // shape, and the bundled adapters now live in `wheel-std-extensions`,
        // which is above this crate and must not be a dependency of it.
        struct MockDialer;

        impl crate::socket::SocketDialer for MockDialer {
            fn kind(&self) -> &str {
                "tcp"
            }
            fn dial<'a>(
                &'a self,
                _to: &'a crate::Address,
            ) -> crate::BoxFuture<
                'a,
                Result<Box<dyn crate::socket::Socket>, crate::socket::SocketError>,
            > {
                Box::pin(async {
                    Err(crate::socket::SocketError::Unreachable {
                        kind: "tcp".into(),
                        address: crate::Address::new("tcp", "nowhere"),
                        reason: "the mock dialer reaches nothing".into(),
                    })
                })
            }
        }

        let ex = Extensions::builder()
            .dialer("tcp", Arc::new(MockDialer))
            .build();
        assert!(ex.dialer("tcp").is_some());
        assert!(ex.dialer("unix").is_none());
        // A listener is registered the same way.
        assert!(ex.listener("tcp").is_none());
    }

    #[test]
    fn a_registry_with_no_agent_has_no_default() {
        let ex = Extensions::new();
        assert!(ex.default_agent().is_none());
        assert!(ex.agent_for_source_kind("openai").is_none());
        assert!(ex.default_program().is_none());
        assert!(ex.agent_names().is_empty());
    }

    #[test]
    fn a_custom_codec_can_replace_the_identity_one_under_its_own_name() {
        use crate::packet::JsonCodec;
        let ex = Extensions::builder()
            .codec("json", Arc::new(JsonCodec))
            .build();
        assert!(ex.codec("json").is_some());
        assert!(
            ex.codec("vec").is_some(),
            "the identity codec is always present"
        );
        assert!(ex.codec_names().contains(&"json".to_string()));
    }

    /// A listener is registered and looked up by name, and its address is
    /// reachable — the whole point of registering one is that a caller can
    /// then find it and learn where to connect.
    #[test]
    fn a_registered_listener_is_found_by_name_and_knows_its_address() {
        struct MockListener;

        impl crate::socket::SocketListener for MockListener {
            fn kind(&self) -> &str {
                "mock"
            }

            fn local_addr(&self) -> crate::Address {
                crate::Address::new("mock", "127.0.0.1:0")
            }

            fn accept(
                &mut self,
            ) -> crate::BoxFuture<
                '_,
                Result<Option<Box<dyn crate::socket::Socket>>, crate::socket::SocketError>,
            > {
                Box::pin(async { Ok(None) })
            }

            fn close(&mut self) -> crate::BoxFuture<'_, Result<(), crate::socket::SocketError>> {
                Box::pin(async { Ok(()) })
            }
        }

        let ex = Extensions::builder()
            .listener("mock", Arc::new(MockListener))
            .build();
        let listener = ex.listener("mock").expect("registered by name");
        assert_eq!(listener.kind(), "mock");
        assert_eq!(listener.local_addr().value, "127.0.0.1:0");
        assert!(
            ex.listener("other").is_none(),
            "an unregistered name is absent"
        );
    }

    /// The dialer's error path is what a caller sees when the address cannot
    /// be reached, so the shape of that error is part of the contract.
    #[tokio::test]
    async fn a_dial_that_cannot_reach_its_target_says_which_address() {
        struct MockDialer;

        impl crate::socket::SocketDialer for MockDialer {
            fn kind(&self) -> &str {
                "tcp"
            }

            fn dial<'a>(
                &'a self,
                to: &'a crate::Address,
            ) -> crate::BoxFuture<
                'a,
                Result<Box<dyn crate::socket::Socket>, crate::socket::SocketError>,
            > {
                Box::pin(async move {
                    Err(crate::socket::SocketError::Unreachable {
                        kind: "tcp".into(),
                        address: to.clone(),
                        reason: "nothing is listening".into(),
                    })
                })
            }
        }

        let ex = Extensions::builder()
            .dialer("tcp", Arc::new(MockDialer))
            .build();
        let dialer = ex.dialer("tcp").expect("registered by name");
        let target = crate::Address::new("tcp", "127.0.0.1:1");
        let Err(err) = dialer.dial(&target).await else {
            panic!("the mock dialer reaches nothing, so it must fail");
        };
        let msg = err.to_string();
        assert!(
            msg.contains("127.0.0.1:1"),
            "the address must be named: {msg}"
        );
        assert!(
            msg.contains("nothing is listening"),
            "the reason too: {msg}"
        );
    }

    /// A deployment registers a listener under a name it already uses. First
    /// registration wins, so a deployment's own implementation is not
    /// silently replaced — the same rule the other registrations follow.
    #[test]
    fn the_first_registration_of_a_name_wins() {
        struct MockListener;
        impl crate::socket::SocketListener for MockListener {
            fn kind(&self) -> &str {
                "first"
            }
            fn local_addr(&self) -> crate::Address {
                crate::Address::new("mock", "first")
            }
            fn accept(
                &mut self,
            ) -> crate::BoxFuture<
                '_,
                Result<Option<Box<dyn crate::socket::Socket>>, crate::socket::SocketError>,
            > {
                Box::pin(async { Ok(None) })
            }
            fn close(&mut self) -> crate::BoxFuture<'_, Result<(), crate::socket::SocketError>> {
                Box::pin(async { Ok(()) })
            }
        }

        let mut ex = Extensions::new();
        ex.register_listener("mock", Arc::new(MockListener));
        ex.register_listener("mock", Arc::new(MockListener));
        assert_eq!(ex.listener("mock").unwrap().kind(), "first");
    }

    /// An agent is found by the KIND its source declares, so a node that says
    /// `harness: openai` finds its implementation without naming it.
    ///
    /// The FIRST agent registered also becomes the default, so a registry with
    /// any agent in it always answers for any kind — that fallback is the
    /// reason it exists.
    #[test]
    fn an_agent_is_found_by_the_kind_its_source_declares() {
        let ex = Extensions::builder()
            .agent(
                "a",
                Arc::new(MockAgent {
                    source: AgentSource::openai("https://api.example/v1"),
                }),
            )
            .agent(
                "b",
                Arc::new(MockAgent {
                    source: AgentSource::openai("https://other.example/v1"),
                }),
            )
            .build();
        let found = ex
            .agent_for_source_kind("openai")
            .expect("one is registered");
        assert_eq!(found.source().kind, "openai");
        // No agent of that kind — but the first one registered is the
        // default, so the lookup still answers rather than leaving the caller
        // with nothing.
        let fallback = ex
            .agent_for_source_kind("anthropic")
            .expect("the default answers for it");
        assert_eq!(fallback.source().kind, "openai");
    }

    /// With NO agent registered at all, there is no default to fall back to,
    /// so the lookup finds nothing — which is the honest answer for a
    /// registry that was never populated.
    #[test]
    fn an_empty_registry_has_no_agent_for_any_kind() {
        let ex = Extensions::new();
        assert!(ex.agent_for_source_kind("openai").is_none());
        assert!(ex.default_agent().is_none());
    }
}
