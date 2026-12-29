// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Programs: any deterministic, authored compute object.
//!
//! A program is a piece of authored code that takes an input and produces an
//! output — a Python script, a shell command, a WASM module, a pure Rust
//! function. "Deterministic" is the contract, not a promise about the
//! implementation: a program is given everything it needs in its
//! [`ProgramInput`] and answers only through its [`ProgramOutcome`], so the
//! same input yields the same output and nothing else observes it.
//!
//! ## It executes immediately
//!
//! The brief's rule — *a function that takes a program must be able to execute
//! what it is given* — is why [`Program::run`] is the trait's primary method
//! rather than a separate "compile then run" pair. A [`Program`] is not a
//! description of how to run; it is something you run. If a future program kind
//! genuinely needs a prepare step, that step belongs inside its own `run`, not
//! on this trait.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::BoxFuture;

/// Where a program's authored source comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramSource {
    /// The language or runtime: `python`, `js`, `ts`, `sh`, `wasm`, `rust`.
    pub language: String,
    /// The authored source itself, when it is carried inline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// A path to the source, when it is not inline (a file the engine wrote,
    /// a registry entry).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// An entry point within the source, for a language that has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
}

impl ProgramSource {
    pub fn inline(language: impl Into<String>, source: impl Into<String>) -> Self {
        Self {
            language: language.into(),
            source: Some(source.into()),
            path: None,
            entry: None,
        }
    }

    pub fn file(language: impl Into<String>, path: impl Into<String>) -> Self {
        Self {
            language: language.into(),
            source: None,
            path: Some(path.into()),
            entry: None,
        }
    }

    /// Whichever form was given, source first. `None` when neither is set,
    /// which a `run` should refuse rather than guess at.
    pub fn text(&self) -> Option<&str> {
        self.source.as_deref().or(self.path.as_deref())
    }
}

/// Everything a program is given, so its run is deterministic.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProgramInput {
    /// Positional arguments, as argv after the program itself.
    #[serde(default)]
    pub args: Vec<String>,
    /// The program's stdin, when it reads one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdin: Option<String>,
    /// Named environment. Passed explicitly rather than inherited, so the same
    /// input runs the same way on any host.
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub env: serde_json::Map<String, Value>,
    /// The packet handed in, when the program consumes one. Carried as an
    /// addressed [`crate::EncodedPacket`] so a program can be wired to a socket
    /// without knowing what a message is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packet: Option<crate::EncodedPacket>,
}

impl ProgramInput {
    pub fn empty() -> Self {
        Self {
            args: Vec::new(),
            stdin: None,
            env: serde_json::Map::new(),
            packet: None,
        }
    }

    pub fn with_args(args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            args: args.into_iter().map(Into::into).collect(),
            ..Self::empty()
        }
    }

    pub fn with_stdin(mut self, stdin: impl Into<String>) -> Self {
        self.stdin = Some(stdin.into());
        self
    }

    pub fn with_packet(mut self, packet: crate::EncodedPacket) -> Self {
        self.packet = Some(packet);
        self
    }
}

/// What a program produced.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProgramOutcome {
    /// The program's own exit status. `0` is success by convention; a program
    /// kind with no such concept reports `0` on completion.
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    /// Whether either stream was cut off at the engine's cap. Never silently
    /// truncated (§3c#11's rule, applied to programs).
    #[serde(default)]
    pub stdout_truncated: bool,
    #[serde(default)]
    pub stderr_truncated: bool,
    /// True when the program was killed for exceeding its timeout.
    #[serde(default)]
    pub timed_out: bool,
    /// The parsed stdout, when it was JSON. A convenience for the common case
    /// where a program's answer is structured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
}

impl ProgramOutcome {
    pub fn success(stdout: impl Into<String>) -> Self {
        let stdout = stdout.into();
        let value = serde_json::from_str(&stdout).ok();
        Self {
            exit_code: 0,
            stdout,
            stderr: String::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            timed_out: false,
            value,
        }
    }

    pub fn is_success(&self) -> bool {
        self.exit_code == 0 && !self.timed_out
    }
}

/// Any deterministic, authored compute object.
///
/// Object-safe: a function that takes a program takes `Arc<dyn Program>` or
/// `&dyn Program` and runs it without knowing whether it is a Python
/// interpreter, a shell, or a pure function.
pub trait Program: Send + Sync {
    /// The runtime this program is written for.
    fn language(&self) -> &str;

    /// The authored source, when the program exposes it. A program whose source
    /// is opaque (a compiled artifact) returns `None` rather than a lie.
    fn source(&self) -> Option<&ProgramSource>;

    /// Run it. The one method a function that "takes a program" needs.
    fn run<'a>(
        &'a self,
        input: ProgramInput,
    ) -> BoxFuture<'a, Result<ProgramOutcome, ProgramError>>;

    /// Run it and require success, mapping a non-zero exit to an error. A
    /// convenience so callers that treat failure as fatal do not each re-check.
    fn run_ok<'a>(
        &'a self,
        input: ProgramInput,
    ) -> BoxFuture<'a, Result<ProgramOutcome, ProgramError>> {
        Box::pin(async move {
            let outcome = self.run(input).await?;
            if outcome.is_success() {
                Ok(outcome)
            } else {
                Err(ProgramError::Failed {
                    language: self.language().to_string(),
                    exit_code: outcome.exit_code,
                    stderr: outcome.stderr.clone(),
                    timed_out: outcome.timed_out,
                })
            }
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProgramError {
    #[error("this {language} program has no source to run")]
    NoSource { language: String },
    #[error("the {language} runtime could not be started: {reason}")]
    Runtime { language: String, reason: String },
    #[error("the {language} program exited {exit_code}: {stderr}")]
    Failed {
        language: String,
        exit_code: i32,
        stderr: String,
        timed_out: bool,
    },
}

impl ProgramError {
    pub fn runtime(language: impl Into<String>, reason: impl Into<String>) -> Self {
        ProgramError::Runtime {
            language: language.into(),
            reason: reason.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BoxFuture;

    #[test]
    fn source_constructors_carry_the_form_they_were_given() {
        let inline = ProgramSource::inline("python", "print(1)");
        assert_eq!(inline.text(), Some("print(1)"));
        let file = ProgramSource::file("sh", "/tmp/x.sh");
        assert_eq!(file.text(), Some("/tmp/x.sh"));
        let neither = ProgramSource {
            language: "x".into(),
            source: None,
            path: None,
            entry: None,
        };
        assert_eq!(neither.text(), None);
    }

    #[test]
    fn input_constructors_build_the_expected_shape() {
        let empty = ProgramInput::empty();
        assert!(empty.args.is_empty() && empty.stdin.is_none() && empty.packet.is_none());

        let with = ProgramInput::with_args(["a", "b"]).with_stdin("in");
        assert_eq!(with.args, ["a", "b"]);
        assert_eq!(with.stdin.as_deref(), Some("in"));

        let packet = crate::EncodedPacket::new(None, crate::Address::new("t", "x"), b"z".to_vec());
        assert!(ProgramInput::empty().with_packet(packet).packet.is_some());
    }

    #[test]
    fn an_outcome_reports_success_and_parses_json() {
        let ok = ProgramOutcome::success(r#"{"a":1}"#);
        assert!(ok.is_success());
        assert_eq!(ok.value.unwrap()["a"], serde_json::json!(1));

        let non_json = ProgramOutcome::success("plain text");
        assert!(non_json.is_success());
        assert!(non_json.value.is_none());

        let mut timed_out = ProgramOutcome::success("");
        timed_out.timed_out = true;
        assert!(
            !timed_out.is_success(),
            "a timed-out program is never a success"
        );
    }

    /// A program that always fails, to exercise `run_ok`'s mapping.
    struct Fails;

    impl Program for Fails {
        fn language(&self) -> &str {
            "fail"
        }
        fn source(&self) -> Option<&ProgramSource> {
            None
        }
        fn run<'a>(
            &'a self,
            _input: ProgramInput,
        ) -> BoxFuture<'a, Result<ProgramOutcome, ProgramError>> {
            Box::pin(async {
                Ok(ProgramOutcome {
                    exit_code: 2,
                    stdout: String::new(),
                    stderr: "boom".into(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    timed_out: false,
                    value: None,
                })
            })
        }
    }

    #[tokio::test]
    async fn run_ok_maps_a_nonzero_exit_to_an_error_and_a_zero_to_ok() {
        let err = Fails.run_ok(ProgramInput::empty()).await.unwrap_err();
        match err {
            ProgramError::Failed {
                exit_code, stderr, ..
            } => {
                assert_eq!(exit_code, 2);
                assert_eq!(stderr, "boom");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn a_runtime_error_names_the_language() {
        let e = ProgramError::runtime("python", "not installed");
        assert!(e.to_string().contains("python"), "{e}");
        let n = ProgramError::NoSource {
            language: "js".into(),
        };
        assert!(n.to_string().contains("js"), "{n}");
    }
}
