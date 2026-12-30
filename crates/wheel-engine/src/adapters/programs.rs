// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or project root for terms.

//! `script` nodes as [`Script`]s, over the bundled [`Program`] adapters.
//!
//! The engine's script runner (`api/script_routes.rs`) is where script execution
//! was gated off behind `WHEEL_SCRIPT_EXEC` and a per-node uid-isolation
//! self-check. That gate stays exactly where it is — it is a *policy* about
//! whether a deployment runs untrusted authored code at all, and moving it into
//! a primitive would be the wrong direction. What moves here is the *mechanism*:
//! the spawn, the capped drain, the timeout, the private run directory. That
//! mechanism is now
//! [`CommandProgram`](wheel_std_extensions::adapters::program::CommandProgram), so a
//! `script` node is a [`Script`], and a function that takes a [`Program`] runs
//! it without knowing a node exists.

use std::path::PathBuf;
use std::sync::Arc;

use crate::Config;

use wheel_board::{ScriptConfig, ScriptLanguage};
use wheel_core::derived::Script;
use wheel_core::program::{Program, ProgramSource};
use wheel_core::Extensions;
use wheel_kernel::spawn::NodeUid;
use wheel_std_extensions::adapters::program::{CommandProgram, CommandSpec};
use wheel_std_extensions::supervisor::node_socket;

/// A `script` node's authored code, as a [`Script`].
///
/// The [`Program`] it runs is the bundled [`CommandProgram`] for its language,
/// carrying this node's source. A deployment that ships a different interpreter
/// registers it and can reach it through [`crate::adapters::engine_components`];
/// the language → executable mapping is [`CommandSpec::for_language`], the one
/// place it lives.
pub struct ScriptProgram {
    name: String,
    language: String,
    source: String,
    program: Arc<dyn Program>,
}

impl ScriptProgram {
    /// Its program runs as `run_as`, which must own `work_root`.
    ///
    /// Build it from a node's script config. `None` when this build carries no
    /// program for that language — reported to the caller, never a silent
    /// fallback to a different interpreter (which would execute authored code
    /// the operator did not write for that runtime) — and `None` without a uid
    /// split that gives `run_as` a uid of its own, the same gate the engine's
    /// script route has. Under one the child is told `cfg`'s node socket.
    pub fn from_config(
        name: impl Into<String>,
        config: &ScriptConfig,
        work_root: PathBuf,
        run_as: NodeUid,
        cfg: &Config,
    ) -> Option<Self> {
        if wheel_kernel::spawn::uid_block().is_none() || run_as.uid().is_none() {
            return None;
        }
        Self::ungated(name, config, work_root, run_as, node_socket(cfg))
    }

    fn ungated(
        name: impl Into<String>,
        config: &ScriptConfig,
        work_root: PathBuf,
        run_as: NodeUid,
        cli_socket: Option<PathBuf>,
    ) -> Option<Self> {
        let language = language_name(config.language);
        let spec = CommandSpec::for_language(language)?;
        let program = CommandProgram::new(
            language,
            spec,
            ProgramSource::inline(language, config.source.clone()),
            work_root,
            run_as,
        )
        .with_cli_socket(cli_socket);
        Some(Self {
            name: name.into(),
            language: language.to_string(),
            source: config.source.clone(),
            program: Arc::new(program),
        })
    }

    /// A script over any program, so a deployment can back a script with
    /// something other than a bundled interpreter.
    pub fn over(
        name: impl Into<String>,
        language: impl Into<String>,
        source: impl Into<String>,
        program: Arc<dyn Program>,
    ) -> Self {
        Self {
            name: name.into(),
            language: language.into(),
            source: source.into(),
            program,
        }
    }
}

impl Script for ScriptProgram {
    fn name(&self) -> &str {
        &self.name
    }

    fn language(&self) -> &str {
        &self.language
    }

    fn source(&self) -> &str {
        &self.source
    }

    fn program(&self) -> Arc<dyn Program> {
        self.program.clone()
    }
}

fn language_name(language: ScriptLanguage) -> &'static str {
    match language {
        ScriptLanguage::Python => "python",
        ScriptLanguage::Js => "js",
        ScriptLanguage::Ts => "ts",
    }
}

/// The registry the engine boots with: the codecs and socket adapters it
/// carries, so a caller looks one up rather than reaching for a concrete type.
///
/// Programs are not registered here because a [`Program`] bakes in its source,
/// and a `script` node's source is per-node — a `Script` builds its own program
/// (see [`ScriptProgram::from_config`]). A deployment that owns a program with
/// independent identity (a WASM runtime, a shared binary) registers it through
/// [`Extensions::register_program`].
pub fn engine_extensions() -> Extensions {
    Extensions::builder()
        .codec("agent-prompt", Arc::new(super::messages::EngineCodes))
        .build()
}

/// The [`Program`] a language resolves to, if this build carries one. The one
/// place a caller asks instead of naming an executable.
pub fn program_for_language(
    language: &str,
    run_as: NodeUid,
    cfg: &Config,
) -> Option<Arc<dyn Program>> {
    let spec = CommandSpec::for_language(language)?;
    let source = ProgramSource::inline(language, "");
    let program = CommandProgram::new(language, spec, source, std::env::temp_dir(), run_as);
    Some(Arc::new(program.with_cli_socket(node_socket(cfg))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn me() -> NodeUid {
        NodeUid::for_slot(0).unwrap()
    }
    use wheel_core::program::ProgramInput;

    fn root() -> PathBuf {
        let d = std::env::temp_dir().join(format!("wheel-script-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn authored_code_gets_no_program_without_a_split() {
        let engine = crate::api::test_state().cfg;
        let cfg = ScriptConfig {
            language: ScriptLanguage::Python,
            source: "print('hi')".into(),
            timeout_secs: None,
        };
        assert!(ScriptProgram::from_config("s", &cfg, root(), me(), &engine).is_none());
    }

    #[test]
    fn a_script_node_becomes_a_script_over_a_program() {
        let cfg = ScriptConfig {
            language: ScriptLanguage::Python,
            source: "print('hi')".into(),
            timeout_secs: None,
        };
        let script = ScriptProgram::ungated("s", &cfg, root(), me(), None).unwrap();
        assert_eq!(script.language(), "python");
        assert_eq!(script.source(), "print('hi')");
        assert_eq!(script.program().language(), "python");
        assert_eq!(
            script.program().source().unwrap().text(),
            Some("print('hi')")
        );
    }

    #[test]
    fn every_bundled_script_language_resolves() {
        for (language, expected) in [
            (ScriptLanguage::Python, "python"),
            (ScriptLanguage::Js, "js"),
            (ScriptLanguage::Ts, "ts"),
        ] {
            let cfg = ScriptConfig {
                language,
                source: String::new(),
                timeout_secs: None,
            };
            let script = ScriptProgram::ungated("s", &cfg, root(), me(), None).unwrap();
            assert_eq!(script.language(), expected);
        }
    }

    #[tokio::test]
    async fn a_script_runs_its_own_source_through_run() {
        let cfg = ScriptConfig {
            language: ScriptLanguage::Python,
            source: "print('from a real python')".into(),
            timeout_secs: Some(10),
        };
        let script = ScriptProgram::ungated("s", &cfg, root(), me(), None).unwrap();
        let outcome = script.run(vec![]).await.unwrap();
        assert_eq!(outcome.stdout.trim(), "from a real python");
    }

    /// `Script::run` delegates to the program, so a script over ANY program runs
    /// that program — which is the brief's "execute what it is given".
    #[tokio::test]
    async fn a_script_over_an_arbitrary_program_runs_that_program() {
        let engine = crate::api::test_state().cfg;
        let program = program_for_language("sh", me(), &engine).unwrap();
        let script = ScriptProgram::over("s", "sh", "ignored", program);
        let outcome = script.run(vec![]).await.unwrap();
        // The registered `sh` program has empty source, so it succeeds with no
        // output — the point is that `run` reached it at all.
        assert!(outcome.is_success());
    }

    #[test]
    fn the_engine_registry_carries_the_agent_prompt_codec() {
        let ex = engine_extensions();
        assert!(ex.codec("agent-prompt").is_some());
        let _ = ProgramInput::empty();
    }
}
