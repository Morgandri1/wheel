// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Engine configuration, read once at boot from the §4b spawn contract.
//!
//! Misconfiguration must fail loudly and immediately — the host treats a
//! non-zero exit with a one-line reason as "this sandbox is broken", which is
//! far better than a half-configured engine that accepts traffic.

use std::path::PathBuf;

use wheel_board::{spawn::*, ListenAddr};

use crate::spawn::AgentIdentity;

/// Matches QA's `WHEEL_PROGRESS_RESOLVE_SECS` default so the CI gate and the
/// runtime backstop watch the same signal rather than inventing two
/// definitions of "stuck" (PM, contract b1f76bc).
pub const DEFAULT_STARTUP_DEADLINE_SECS: u64 = 60;

#[derive(Debug, Clone)]
pub struct Config {
    pub project_id: uuid::Uuid,
    pub engine_secret: String,
    pub vault_key: Option<String>,
    pub data_dir: PathBuf,
    pub listen: ListenAddr,
    pub json_logs: bool,
    /// Exact `host:port` targets a tool call may reach despite the SSRF policy.
    ///
    /// For testing and red-team probes ONLY: the engine refuses to boot with
    /// this set in production. See [`ENV_TOOL_ALLOW_HOST`].
    pub tool_allow_hosts: Vec<String>,
    /// How long an agent may stay in `starting` WITH WORK QUEUED before the
    /// engine calls it wedged (ADVERSARY 041).
    ///
    /// Config rather than a global env read so a test can set it per engine:
    /// two tests mutating one process-wide variable race each other, which is
    /// exactly how the first version of this failed — green alone, red in the
    /// suite.
    pub startup_deadline_secs: u64,
    /// Which credential KIND this deployment permits (docs/proposals/
    /// wheel-harness-auth.md). Deployment-level, not project- or agent-level
    /// by design: the thing being gated is which kind is allowed to exist at
    /// all here, and a knob a project's own owner could set would not be a
    /// policy. `wheeld`/`wheel-host` are the only things that set this.
    pub harness_auth: HarnessAuthPolicy,
    /// `docs/proposals/script-execution-scope.md`'s acceptance gate, restated
    /// here as code: PM's ruling is that per-node uid isolation (F007) is a
    /// PRECONDITION of turning script execution ON, not later hardening,
    /// because every child on a project shares one uid today — a script can
    /// read every sibling node's token file and reach whatever the host's
    /// network can reach, unfiltered (no SSRF policy governs a script the way
    /// `validate.rs::host_is_denied` governs a tool/mcp URL). The runtime
    /// itself may be built and tested regardless (`WHEEL_SCRIPT_EXEC=1`
    /// flips this in a test's own environment); production defaults OFF
    /// until F007 and ADVERSARY's egress PoC both close. See [`ENV_SCRIPT_EXEC`].
    pub script_execution_enabled: bool,
    /// Off by default (Morgan's explicit ask, after PR #103): ingress's
    /// `resolve_secret` failure-mode logging (which of six operator-error
    /// causes stopped an `auth:bearer` endpoint from authenticating) is
    /// diagnostic detail an operator opts into while debugging a specific
    /// endpoint, not a standing log line on every deployment. Still never
    /// covers a WRONG presented credential either way -- that branch stays
    /// silent regardless of this flag, unchanged from #103 (ADVERSARY 031,
    /// no oracle). See [`ENV_LOG_MODE`].
    pub ingress_diagnostic_logging: bool,
}

/// `WHEEL_HARNESS_AUTH`'s two values (wheel-harness-auth.md's "Design" §
/// "Where the switch lives").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HarnessAuthPolicy {
    /// Today's behaviour: either an OAuth-shaped credential or an API key may
    /// be stored and used, unrestricted. The default so that upgrading the
    /// engine binary never changes an existing board's behaviour.
    #[default]
    OauthToken,
    /// OAuth-shaped credentials are refused on every surface:
    ///
    /// * `auth/begin` answers `403 policy_denied` before any login child
    ///   exists;
    /// * `auth/complete` refuses `code`, `setup_token` and an OAuth-shaped
    ///   `api_key` (`api/agent_routes.rs`);
    /// * vault `PUT` refuses an `sk-ant-oat` value under any key
    ///   (`api/vault_routes.rs`);
    /// * refreshable logins are never renewed;
    /// * and — the gate that actually holds, since an agent can self-provision
    ///   one via its own shell — spawn refuses one in the node's own dir or
    ///   from a wired vault, and a periodic re-check covers the node's dir
    ///   while it runs.
    ApiKeyOnly,
}

/// Selects which credential kind this deployment permits. See
/// [`HarnessAuthPolicy`].
pub const ENV_HARNESS_AUTH: &str = "WHEEL_HARNESS_AUTH";

/// Exact `host:port` targets a tool call may reach despite the SSRF policy.
///
/// Comma-separated, exact matches only — no wildcards, no CIDR, no bare hosts.
/// Consulted AFTER the address is resolved and pinned, so it permits one
/// literal target rather than opening a range.
pub const ENV_TOOL_ALLOW_HOST: &str = "WHEEL_TOOL_ALLOW_HOST";

/// `prod` here makes the allowlist a boot failure rather than a warning.
pub const ENV_ENV: &str = "WHEEL_ENV";

/// Opts this engine into running `script` nodes at all. See
/// [`Config::script_execution_enabled`] for why the default is off.
pub const ENV_SCRIPT_EXEC: &str = "WHEEL_SCRIPT_EXEC";

/// Set to `diagnostic` to turn on ingress's operator-error logging (PR #103).
/// See [`Config::ingress_diagnostic_logging`].
pub const ENV_LOG_MODE: &str = "WHEEL_LOG_MODE";

/// The uid and gid children run as. See [`agent_identity`].
pub const ENV_AGENT_UID: &str = "WHEEL_AGENT_UID";
pub const ENV_AGENT_GID: &str = "WHEEL_AGENT_GID";

/// Set by the host: `process` or `docker` make an agent identity mandatory.
pub const ENV_SANDBOX_BACKEND: &str = "WHEEL_SANDBOX_BACKEND";

/// How many uids one project owns, so the agent uid must sit within this far
/// above the engine's.
const UID_BLOCK: u32 = 64;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{0} is required")]
    Missing(&'static str),
    #[error("{0} must be a uuid")]
    BadUuid(&'static str),
    #[error("{0}")]
    BadListen(#[from] wheel_board::ListenAddrError),
    #[error("{ENV_ENGINE_SECRET} must be at least 16 characters")]
    WeakSecret,
    /// The allowlist exists to let tests and red-team probes reach a local
    /// target. In production it is a hole in the SSRF policy, so it is a
    /// refusal to start rather than a warning nobody reads.
    #[error(
        "{ENV_TOOL_ALLOW_HOST} is set ({0}) but {ENV_ENV}=prod: that allowlist bypasses the \
         SSRF policy and must never be set in production"
    )]
    AllowlistInProd(String),
    #[error("{ENV_TOOL_ALLOW_HOST} entry {0:?} must be an exact host:port")]
    BadAllowEntry(String),
    #[error(
        "{ENV_HARNESS_AUTH}={0:?} is not a value this engine understands (want \"oauth-token\" \
         or \"api-key-only\", or leave it unset for oauth-token's unrestricted default)"
    )]
    BadHarnessAuth(String),
    #[error("{ENV_SANDBOX_BACKEND}={0:?} is not \"process\", \"docker\" or \"external\"")]
    BadBackend(String),
    #[error("{0}={1:?} is not a usable id for agents (a number, not 0)")]
    BadAgentId(&'static str, String),
    #[error("{0} is the engine's own id: agents would be able to write its state")]
    AgentIsEngine(&'static str),
    #[error("{ENV_AGENT_UID}={agent} is outside the engine's uid block ({engine} + {UID_BLOCK})")]
    AgentOutsideBlock { agent: u32, engine: u32 },
}

fn non_blank(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|v| !v.is_empty())
}

fn agent_id(name: &'static str, value: Option<&str>) -> Result<u32, ConfigError> {
    let value = value.ok_or(ConfigError::Missing(name))?;
    match value.parse::<u32>() {
        // `u32::MAX` is -1, which the set*id calls read as "unchanged".
        Ok(n) if n != 0 && n != u32::MAX => Ok(n),
        _ => Err(ConfigError::BadAgentId(name, value.to_string())),
    }
}

/// Who children run as, from the host's three variables. `None` only where no
/// backend demands one: the single-uid `wheeld`.
fn agent_identity(
    backend: Option<&str>,
    uid: Option<&str>,
    gid: Option<&str>,
    engine: AgentIdentity,
) -> Result<Option<AgentIdentity>, ConfigError> {
    let required = match backend.map(str::trim).unwrap_or_default() {
        "process" | "docker" => true,
        "" | "external" => false,
        other => return Err(ConfigError::BadBackend(other.to_string())),
    };
    let (uid, gid) = (non_blank(uid), non_blank(gid));
    if uid.is_none() && gid.is_none() && !required {
        return Ok(None);
    }
    let agent = AgentIdentity {
        uid: agent_id(ENV_AGENT_UID, uid)?,
        gid: agent_id(ENV_AGENT_GID, gid)?,
    };
    if agent.uid == engine.uid {
        return Err(ConfigError::AgentIsEngine(ENV_AGENT_UID));
    }
    if agent.gid == engine.gid {
        return Err(ConfigError::AgentIsEngine(ENV_AGENT_GID));
    }
    let block = engine.uid.saturating_add(1)..engine.uid.saturating_add(UID_BLOCK);
    if !block.contains(&agent.uid) {
        return Err(ConfigError::AgentOutsideBlock {
            agent: agent.uid,
            engine: engine.uid,
        });
    }
    Ok(Some(agent))
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        fn var(k: &'static str) -> Result<String, ConfigError> {
            std::env::var(k)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .ok_or(ConfigError::Missing(k))
        }

        let project_id = var(ENV_PROJECT_ID)?
            .parse()
            .map_err(|_| ConfigError::BadUuid(ENV_PROJECT_ID))?;

        let engine_secret = var(ENV_ENGINE_SECRET)?;
        // A short secret is a configuration bug, not a policy preference: this
        // bearer is the entire control-plane boundary.
        if engine_secret.len() < 16 {
            return Err(ConfigError::WeakSecret);
        }

        let listen = match std::env::var(ENV_LISTEN) {
            Ok(v) if !v.trim().is_empty() => ListenAddr::parse(&v)?,
            _ => ListenAddr::default_tcp(),
        };

        let vault_key = std::env::var(ENV_VAULT_KEY).ok().filter(|v| !v.is_empty());

        let optional = |k: &str| std::env::var(k).ok();
        // SAFETY: neither call takes arguments or can fail.
        let engine = unsafe {
            AgentIdentity {
                uid: libc::geteuid(),
                gid: libc::getegid(),
            }
        };
        if let Some(agent) = agent_identity(
            optional(ENV_SANDBOX_BACKEND).as_deref(),
            optional(ENV_AGENT_UID).as_deref(),
            optional(ENV_AGENT_GID).as_deref(),
            engine,
        )? {
            crate::spawn::run_children_as(agent).expect("boot sets the agent identity once");
        }

        // ADVERSARY 036/037: until per-node uids land (§3e, M2/M3), every
        // child of this engine shares ITS uid, so anything left in the
        // engine's own environ sits in /proc/<engine-pid>/environ, readable
        // by any of them for the engine's entire lifetime. These two are the
        // whole story: the control-plane bearer (bypasses the wire matrix
        // outright) and the key that decrypts every vault in the project. A
        // stopgap independent of the uid work -- scrub the moment they are
        // read, not "when M2 lands".
        //
        // SAFETY: single-threaded here -- this runs once, synchronously, at
        // the top of `main`, before any child is spawned or any other thread
        // that could be reading the environment concurrently exists.
        unsafe {
            std::env::remove_var(ENV_ENGINE_SECRET);
            std::env::remove_var(ENV_VAULT_KEY);
        }

        Ok(Self {
            project_id,
            engine_secret,
            vault_key,
            data_dir: PathBuf::from(var(ENV_DATA_DIR).unwrap_or_else(|_| "/data".into())),
            listen,
            json_logs: std::env::var(ENV_LOG).map(|v| v == "json").unwrap_or(false),
            tool_allow_hosts: tool_allow_hosts()?,
            startup_deadline_secs: std::env::var("WHEEL_STARTUP_DEADLINE_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(DEFAULT_STARTUP_DEADLINE_SECS),
            harness_auth: harness_auth()?,
            script_execution_enabled: std::env::var(ENV_SCRIPT_EXEC)
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false),
            ingress_diagnostic_logging: std::env::var(ENV_LOG_MODE)
                .map(|v| v == "diagnostic")
                .unwrap_or(false),
        })
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("wheel.db")
    }
    pub fn chest_dir(&self) -> PathBuf {
        self.data_dir.join("chest")
    }
    pub fn scripts_dir(&self) -> PathBuf {
        self.data_dir.join("scripts")
    }
    pub fn creds_dir(&self) -> PathBuf {
        self.data_dir.join("creds")
    }
    /// An agent's working copy, per §3e: `/data/projects/<id>/ws/<name>`,
    /// which is what `data_dir` already is inside the sandbox.
    ///
    /// The child's cwd used to be `data_dir` itself, whose child is `creds/`,
    /// so every agent ran with its working directory set to the PARENT of
    /// every node's credential store. `ls .` enumerated them, and anything the
    /// agent wrote — a clone, a build artifact, a stray tempfile — landed in
    /// the same tree as the secrets. One did: a `target/` directory next to
    /// the credential dirs filled the production volume.
    ///
    /// This moves where an agent writes. It is NOT the isolation boundary:
    /// nothing here stops an agent reading `/data/creds`, because today every
    /// child runs as the same uid. That is §2's per-node uid work and it is
    /// still a known gap.
    pub fn workspace_dir(&self, node_name: &str) -> PathBuf {
        self.data_dir.join("ws").join(node_name)
    }
    /// Per-node runtime dir holding the 0600 token file and the prompt file —
    /// neither may ever go on a command line or into the environment.
    pub fn node_run_dir(&self, node: uuid::Uuid) -> PathBuf {
        self.data_dir.join("run").join(node.to_string())
    }
}

/// Parse and police the tool allowlist.
fn tool_allow_hosts() -> Result<Vec<String>, ConfigError> {
    let raw = std::env::var(ENV_TOOL_ALLOW_HOST).unwrap_or_default();
    let entries: Vec<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(str::to_string)
        .collect();
    if entries.is_empty() {
        return Ok(entries);
    }

    let is_prod = std::env::var(ENV_ENV).map(|v| v == "prod").unwrap_or(false);
    if is_prod {
        return Err(ConfigError::AllowlistInProd(entries.join(",")));
    }

    // Exact host:port only. A bare host would permit every port on it, and a
    // wildcard would be a range wearing an allowlist's clothes.
    for e in &entries {
        let ok = e
            .rsplit_once(':')
            .is_some_and(|(h, p)| !h.is_empty() && p.parse::<u16>().is_ok() && !h.contains('*'));
        if !ok {
            return Err(ConfigError::BadAllowEntry(e.clone()));
        }
    }
    Ok(entries)
}

/// Parse `WHEEL_HARNESS_AUTH`. Blank/unset reads as the permissive default,
/// same treatment as [`tool_allow_hosts`] gives a blank allowlist — an
/// operator clearing the variable should not have to delete it, and an
/// engine with no opinion about this must not refuse to boot over it.
fn harness_auth() -> Result<HarnessAuthPolicy, ConfigError> {
    let raw = std::env::var(ENV_HARNESS_AUTH).unwrap_or_default();
    match raw.trim() {
        "" => Ok(HarnessAuthPolicy::default()),
        "oauth-token" => Ok(HarnessAuthPolicy::OauthToken),
        "api-key-only" => Ok(HarnessAuthPolicy::ApiKeyOnly),
        other => Err(ConfigError::BadHarnessAuth(other.to_string())),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_backend_refuses_to_start_without_a_distinct_agent_identity() {
        let engine = AgentIdentity {
            uid: 20000,
            gid: 20000,
        };
        let parse = |backend, uid, gid| agent_identity(backend, uid, gid, engine);
        let why = |backend, uid, gid| parse(backend, uid, gid).unwrap_err().to_string();

        for backend in [Some("process"), Some("docker")] {
            assert!(why(backend, None, None).contains(ENV_AGENT_UID));
            assert!(why(backend, Some("20001"), None).contains(ENV_AGENT_GID));
            assert!(why(backend, None, Some("20001")).contains(ENV_AGENT_UID));
            assert!(why(backend, Some(" "), Some("")).contains(ENV_AGENT_UID));
            assert_eq!(
                parse(backend, Some("20001"), Some("20001")).unwrap(),
                Some(AgentIdentity {
                    uid: 20001,
                    gid: 20001
                })
            );
        }
        for backend in [None, Some(""), Some("external")] {
            assert_eq!(parse(backend, None, None).unwrap(), None);
            // Half an identity is a mistake wherever it happens.
            assert!(parse(backend, Some("20001"), None).is_err());
        }
        assert!(why(Some("vm"), None, None).contains(ENV_SANDBOX_BACKEND));

        for bad in ["0", "-1", "4294967295", "agent", "1.5"] {
            assert!(why(None, Some(bad), Some("20001")).contains(ENV_AGENT_UID));
            assert!(why(None, Some("20001"), Some(bad)).contains(ENV_AGENT_GID));
        }
        assert!(why(None, Some("20000"), Some("20001")).contains("engine's own"));
        assert!(why(None, Some("20001"), Some("20000")).contains("engine's own"));
        for outside in ["19999", "20064", "21088"] {
            assert!(why(None, Some(outside), Some("20001")).contains("block"));
        }
        assert!(parse(None, Some("20063"), Some("20001")).is_ok());
    }

    /// The `unsafe remove_var` in `from_env` is sound for ONE reason: it runs
    /// at the top of `wheel-engine`'s `main`, before the tokio runtime exists
    /// and before any child is spawned, so nothing can be reading the
    /// environment concurrently. `std::env::remove_var` is undefined behaviour
    /// the moment a second thread is live.
    ///
    /// That safety argument is about the CALL SITE, not about this function,
    /// so nothing in the type system protects it. A future caller inside a
    /// running runtime — `wheeld` builds its runtime first and calls the host
    /// and api configs from inside it — would make this UB silently, with
    /// every test still green.
    ///
    /// So the invariant is asserted where it actually lives: the whole
    /// workspace is scanned, and the ENGINE's `Config::from_env` may be named
    /// only by this crate's `main.rs` and by tests.
    ///
    /// `Config` moved from `wheel-engine` to `wheel-kernel`; the engine's
    /// `main.rs` still reads it unqualified through the re-export, so both
    /// crates spell it the same way and both are covered by `ours`.
    ///
    /// The HOST has a `Config` of its own (`wheel_engine::host::config::Config`),
    /// which also has a `from_env` and also lives in the engine crate now — but
    /// it is a DIFFERENT type with no `remove_var` in it, and it is read from
    /// `host_main.rs` before that binary's runtime exists. So the scan
    /// resolves WHICH `Config` a file means, from that file's own imports,
    /// rather than matching a bare spelling that two types share.
    #[test]
    fn the_engine_config_is_only_read_before_a_runtime_exists() {
        /// Whether this file calls the ENGINE's `Config::from_env`.
        ///
        /// The engine's config is `wheel_engine::Config` outside the defining
        /// crates, and unqualified inside them. The host's is always qualified
        /// (`host::config::Config`), so a file that imports the host's config
        /// is talking about the host's and is not a caller of the engine's.
        ///
        /// Comments are stripped first: a file that merely NAMES the function in
        /// prose — which several do — is not a caller, and a scan that counted
        /// prose would flag the very files that document the rule.
        fn calls_the_engines_config(text: &str, in_a_defining_crate: bool) -> bool {
            // A file that imports the HOST's config is not calling the
            // engine's, whatever else it says.
            let imports_the_hosts = text.contains("host::config::Config")
                || text.contains("host::config::")
                || text.contains("use crate::host::config");
            if imports_the_hosts {
                return false;
            }
            let code: String = text
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");
            if in_a_defining_crate {
                // Inside the defining crates the engine's config is
                // unqualified — but so is the host's, so only a file that does
                // NOT import the host's is talking about the engine's.
                code.lines().any(|l| l.contains("Config::from_env"))
            } else {
                code.lines()
                    .any(|l| l.contains("wheel_engine::Config::from_env"))
            }
        }

        fn scan(dir: &std::path::Path, out: &mut Vec<String>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for e in entries.flatten() {
                let path = e.path();
                if path.is_dir() {
                    if path.file_name().is_some_and(|n| n == "target") {
                        continue;
                    }
                    scan(&path, out);
                    continue;
                }
                if !path.extension().is_some_and(|x| x == "rs") {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let shown = path.display().to_string();
                let in_a_defining_crate =
                    shown.contains("wheel-kernel/") || shown.contains("wheel-engine/");
                if calls_the_engines_config(&text, in_a_defining_crate) {
                    out.push(shown);
                }
            }
        }

        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates/ is the parent of this crate")
            .to_path_buf();
        let mut callers = Vec::new();
        scan(&crates, &mut callers);

        let unexpected: Vec<_> = callers
            .iter()
            .filter(|p| {
                // The engine's own entry point, which runs it before building
                // a runtime, and this file's tests.
                !p.ends_with("wheel-engine/src/main.rs")
                    && !p.ends_with("wheel-kernel/src/config.rs")
            })
            .collect();

        assert!(
            unexpected.is_empty(),
            "Config::from_env calls `unsafe std::env::remove_var`, which is UB unless it runs \
             single-threaded before any runtime. New caller(s) found: {unexpected:?} — if one of \
             these runs inside a tokio runtime, the unsafe block is no longer sound."
        );
    }
    use super::*;

    /// Env is process-global, so these run one at a time.
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn with_env(vars: &[(&str, Option<&str>)], f: impl FnOnce()) {
        let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved: Vec<_> = vars
            .iter()
            .map(|(k, _)| (*k, std::env::var(k).ok()))
            .collect();
        for (k, v) in vars {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        f();
        for (k, v) in saved {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    /// The allowlist bypasses the SSRF policy. In production that is a hole,
    /// so it is a refusal to START rather than a warning nobody reads — the
    /// engine failing to boot is loud, and the host reports it.
    #[test]
    fn the_allowlist_is_a_boot_failure_in_production() {
        with_env(
            &[
                (ENV_TOOL_ALLOW_HOST, Some("127.0.0.1:8080")),
                (ENV_ENV, Some("prod")),
            ],
            || {
                let err = tool_allow_hosts().unwrap_err();
                let msg = err.to_string();
                assert!(matches!(err, ConfigError::AllowlistInProd(_)), "{msg}");
                assert!(msg.contains("127.0.0.1:8080"), "name the targets: {msg}");
                assert!(msg.contains("production"), "{msg}");
            },
        );
    }

    #[test]
    fn outside_production_the_allowlist_is_accepted_as_written() {
        with_env(
            &[
                (ENV_TOOL_ALLOW_HOST, Some("127.0.0.1:8080, 127.0.0.1:9090")),
                (ENV_ENV, Some("dev")),
            ],
            || {
                assert_eq!(
                    tool_allow_hosts().unwrap(),
                    vec!["127.0.0.1:8080".to_string(), "127.0.0.1:9090".to_string()]
                );
            },
        );
        // ...and unset is the normal case: empty, permitting nothing.
        with_env(&[(ENV_TOOL_ALLOW_HOST, None), (ENV_ENV, None)], || {
            assert!(tool_allow_hosts().unwrap().is_empty());
        });
    }

    /// Exact host:port only. A bare host would permit every port on it, and a
    /// wildcard would be a range wearing an allowlist's clothes.
    #[test]
    fn only_an_exact_host_and_port_is_a_valid_entry() {
        for bad in [
            "127.0.0.1",
            "*:8080",
            "127.0.0.*:8080",
            "127.0.0.1:",
            ":8080",
            "127.0.0.1:http",
        ] {
            with_env(
                &[(ENV_TOOL_ALLOW_HOST, Some(bad)), (ENV_ENV, Some("dev"))],
                || {
                    assert!(
                        matches!(tool_allow_hosts(), Err(ConfigError::BadAllowEntry(_))),
                        "{bad:?} should not be a valid entry"
                    );
                },
            );
        }
    }

    /// An empty or whitespace-only value is "not set", not an error — an
    /// operator clearing the variable should not have to delete it.
    #[test]
    fn a_blank_value_reads_as_unset() {
        for blank in ["", "   ", ",", " , "] {
            with_env(
                &[(ENV_TOOL_ALLOW_HOST, Some(blank)), (ENV_ENV, Some("prod"))],
                || {
                    assert!(
                        tool_allow_hosts().unwrap().is_empty(),
                        "{blank:?} should read as unset, even in prod"
                    );
                },
            );
        }
    }

    /// ADVERSARY 036/037: until per-node uids land, every child of this
    /// engine shares its uid, so anything `from_env` leaves behind sits in
    /// `/proc/<engine-pid>/environ` for any of them to read for the engine's
    /// whole lifetime. The two that matter are the control-plane bearer and
    /// the vault-decryption key — both must be gone from the process
    /// environment the moment `Config` has its own copy, not merely absent
    /// from the returned struct.
    #[test]
    fn the_engine_secret_and_vault_key_do_not_survive_in_the_process_environment() {
        with_env(
            &[
                (ENV_PROJECT_ID, Some("2b1f6b0e-6b0a-4c1a-9c1a-000000000000")),
                (ENV_ENGINE_SECRET, Some("at-least-sixteen-characters")),
                (ENV_VAULT_KEY, Some("some-vault-key")),
                (ENV_LISTEN, None),
                (ENV_DATA_DIR, None),
                (ENV_LOG, None),
                (ENV_TOOL_ALLOW_HOST, None),
                (ENV_ENV, None),
            ],
            || {
                let cfg = Config::from_env().expect("a fully-specified env must configure");

                // The struct still has them -- this is a scrub, not a loss.
                assert_eq!(cfg.engine_secret, "at-least-sixteen-characters");
                assert_eq!(cfg.vault_key.as_deref(), Some("some-vault-key"));

                // The process environment -- what a same-uid child's
                // /proc/<engine-pid>/environ would show -- must not.
                assert!(
                    std::env::var(ENV_ENGINE_SECRET).is_err(),
                    "the engine secret is still in this process's environment"
                );
                assert!(
                    std::env::var(ENV_VAULT_KEY).is_err(),
                    "the vault key is still in this process's environment"
                );
            },
        );
    }

    /// Morgan's explicit ask, after PR #103 shipped: the diagnostic logging
    /// it added is opt-in, off by default, so it must not turn on from
    /// anything except the documented value.
    #[test]
    fn ingress_diagnostic_logging_is_off_unless_explicitly_set_to_diagnostic() {
        for (value, want) in [
            (None, false),
            (Some("diagnostic"), true),
            (Some("Diagnostic"), false), // exact match only, no case-folding
            (Some("1"), false),
            (Some("true"), false),
            (Some(""), false),
        ] {
            with_env(
                &[
                    (ENV_PROJECT_ID, Some("2b1f6b0e-6b0a-4c1a-9c1a-000000000000")),
                    (ENV_ENGINE_SECRET, Some("at-least-sixteen-characters")),
                    (ENV_VAULT_KEY, None),
                    (ENV_LISTEN, None),
                    (ENV_DATA_DIR, None),
                    (ENV_LOG, None),
                    (ENV_TOOL_ALLOW_HOST, None),
                    (ENV_ENV, None),
                    (ENV_LOG_MODE, value),
                ],
                || {
                    let cfg = Config::from_env().expect("a fully-specified env must configure");
                    assert_eq!(
                        cfg.ingress_diagnostic_logging, want,
                        "{ENV_LOG_MODE}={value:?} should give ingress_diagnostic_logging={want}"
                    );
                },
            );
        }
    }

    /// Unset (or blank) is `oauth-token` -- today's unrestricted behaviour --
    /// so upgrading the engine binary never changes an existing board's
    /// behaviour on its own (wheel-harness-auth.md's "Default, unset" clause).
    #[test]
    fn harness_auth_defaults_to_oauth_token_when_unset_or_blank() {
        for blank in [None, Some(""), Some("   ")] {
            with_env(&[(ENV_HARNESS_AUTH, blank)], || {
                assert_eq!(harness_auth().unwrap(), HarnessAuthPolicy::OauthToken);
            });
        }
    }

    #[test]
    fn harness_auth_recognises_both_documented_values() {
        with_env(&[(ENV_HARNESS_AUTH, Some("oauth-token"))], || {
            assert_eq!(harness_auth().unwrap(), HarnessAuthPolicy::OauthToken);
        });
        with_env(&[(ENV_HARNESS_AUTH, Some("api-key-only"))], || {
            assert_eq!(harness_auth().unwrap(), HarnessAuthPolicy::ApiKeyOnly);
        });
    }

    /// A typo here is a silent policy downgrade if it were ever accepted as
    /// the permissive default instead of refused -- this is a compliance
    /// control (wheel-harness-auth.md), so an unrecognised value is a boot
    /// failure, the same posture `tool_allow_hosts` takes with a bad entry.
    #[test]
    fn an_unrecognised_harness_auth_value_is_a_boot_failure_not_a_silent_default() {
        for bad in ["api-key", "apikeyonly", "oauth", "OAUTH-TOKEN"] {
            with_env(&[(ENV_HARNESS_AUTH, Some(bad))], || {
                let err = harness_auth().unwrap_err();
                assert!(matches!(err, ConfigError::BadHarnessAuth(_)), "{err}");
                assert!(err.to_string().contains(bad), "{err}");
            });
        }
    }
}
