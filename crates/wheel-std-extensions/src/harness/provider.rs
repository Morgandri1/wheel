// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Running a harness behind the engine's provider proxy (task 31 M2).
//!
//! The harness is given the proxy's address and a placeholder where its
//! credential would be. The placeholder is the capability that proxy accepts,
//! so it only ever travels in the child's environment: never argv, never a log.

use std::path::Path;

use tokio::process::Command;

/// A value that does not print itself.
#[derive(Clone)]
pub struct Secret<T>(T);

impl<T> Secret<T> {
    pub fn new(value: T) -> Self {
        Self(value)
    }

    pub fn expose(&self) -> &T {
        &self.0
    }
}

impl<T> std::fmt::Debug for Secret<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

/// Which kind of real credential the proxy holds, and so which variable the
/// placeholder goes in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialKind {
    ApiKey,
    OAuthBearer,
}

/// One agent's provider proxy, as the supervisor hands it to a driver.
#[derive(Debug, Clone)]
pub struct ProviderEndpoint {
    pub base_url: String,
    pub placeholder: Secret<String>,
    pub kind: CredentialKind,
}

/// Why a harness with its own login file is not started behind the proxy.
pub const NATIVE_LOGIN_PRESENT: &str = "native login file present; the engine must hold it";

/// Every variable through which Claude accepts a real credential.
const CLAUDE_CREDENTIALS: [&str; 3] = [
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
];

/// Switches that send Claude to another cloud's endpoint instead of the base URL.
const CLAUDE_OTHER_PROVIDERS: [&str; 3] = [
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
];

/// What keeps a Claude child on its proxy, apart from the placeholder.
fn claude_route(endpoint: &ProviderEndpoint) -> [(&'static str, &str); 4] {
    [
        ("ANTHROPIC_BASE_URL", &endpoint.base_url),
        // Without this the CLI also calls the provider directly, past the base URL.
        ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
        // A proxy variable from anywhere must not reroute the loopback leg.
        ("NO_PROXY", "127.0.0.1,localhost"),
        ("no_proxy", "127.0.0.1,localhost"),
    ]
}

fn claude_slot(kind: CredentialKind) -> &'static str {
    match kind {
        CredentialKind::ApiKey => "ANTHROPIC_API_KEY",
        CredentialKind::OAuthBearer => "CLAUDE_CODE_OAUTH_TOKEN",
    }
}

/// The same route as a settings layer of its own.
///
/// The environment is not enough: an `env` block in the user, project or local
/// settings file, all of which the agent can write, overrides it. Claude ranks
/// settings passed by its caller above those files.
///
/// The adapter may put this on a command line, so it carries no secret. A file
/// that overrides the placeholder only gets the agent's own requests refused.
pub(crate) fn claude_settings(endpoint: &ProviderEndpoint) -> serde_json::Value {
    let mut env = serde_json::Map::new();
    for (key, value) in claude_route(endpoint) {
        env.insert(key.into(), value.into());
    }
    let slot = claude_slot(endpoint.kind);
    let cleared = CLAUDE_CREDENTIALS.iter().filter(|key| **key != slot);
    for key in cleared.chain(&CLAUDE_OTHER_PROVIDERS) {
        env.insert((*key).into(), "".into());
    }
    serde_json::json!({ "env": env })
}

/// Point a Claude child at its proxy. Call it after everything else has been
/// put in the command's environment, so nothing re-adds a real credential.
pub(crate) fn apply_claude(
    cmd: &mut Command,
    endpoint: &ProviderEndpoint,
    config_dir: &Path,
) -> std::io::Result<()> {
    // With a login file the CLI talks to the token host itself, carrying the
    // refresh token. Anything but "it is not there" refuses.
    match std::fs::symlink_metadata(config_dir.join(".credentials.json")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
        Ok(_) => return Err(std::io::Error::other(NATIVE_LOGIN_PRESENT)),
    }
    for key in CLAUDE_CREDENTIALS.iter().chain(&CLAUDE_OTHER_PROVIDERS) {
        cmd.env_remove(key);
    }
    cmd.env(claude_slot(endpoint.kind), endpoint.placeholder.expose());
    cmd.envs(claude_route(endpoint));
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashMap;

    pub(crate) const PLACEHOLDER: &str = "placeholder-7f3a9c1e";

    pub(crate) fn endpoint(kind: CredentialKind) -> ProviderEndpoint {
        ProviderEndpoint {
            base_url: "http://127.0.0.1:4100".into(),
            placeholder: Secret::new(PLACEHOLDER.into()),
            kind,
        }
    }

    /// What the child would actually be given.
    fn built(cmd: &Command) -> HashMap<String, String> {
        cmd.as_std()
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?.into(), v?.to_str()?.into())))
            .collect()
    }

    fn with_real_credentials() -> Command {
        let mut cmd = wheel_kernel::spawn::child_command("claude");
        for key in CLAUDE_CREDENTIALS {
            cmd.env(key, format!("real-{key}"));
        }
        cmd.env("ANTHROPIC_BASE_URL", "https://elsewhere.invalid")
            .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "")
            .env("CLAUDE_CODE_USE_BEDROCK", "1")
            .env("NO_PROXY", "example.com")
            .env("UNRELATED", "kept");
        cmd
    }

    fn scratch() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("wheel-provider-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn only_the_placeholder_remains_in_the_slot_matching_the_kind() {
        let dir = scratch();
        for (kind, slot) in [
            (CredentialKind::ApiKey, "ANTHROPIC_API_KEY"),
            (CredentialKind::OAuthBearer, "CLAUDE_CODE_OAUTH_TOKEN"),
        ] {
            let mut cmd = with_real_credentials();
            apply_claude(&mut cmd, &endpoint(kind), &dir).unwrap();
            let env = built(&cmd);
            for key in CLAUDE_CREDENTIALS {
                let expected = (key == slot).then_some(PLACEHOLDER);
                assert_eq!(env.get(key).map(String::as_str), expected, "{key}");
            }
            assert_eq!(env["ANTHROPIC_BASE_URL"], "http://127.0.0.1:4100");
            assert_eq!(env["CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"], "1");
            assert_eq!(env["NO_PROXY"], "127.0.0.1,localhost");
            assert!(!env.contains_key("CLAUDE_CODE_USE_BEDROCK"));
            assert_eq!(env["UNRELATED"], "kept");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_native_login_file_refuses_and_changes_nothing() {
        let dir = scratch();
        let file = dir.join(".credentials.json");
        for dangling in [false, true] {
            if dangling {
                std::os::unix::fs::symlink(dir.join("gone"), &file).unwrap();
            } else {
                std::fs::write(&file, "{}").unwrap();
            }
            let mut cmd = with_real_credentials();
            let before = built(&cmd);
            let error =
                apply_claude(&mut cmd, &endpoint(CredentialKind::ApiKey), &dir).unwrap_err();
            assert_eq!(error.to_string(), NATIVE_LOGIN_PRESENT);
            assert_eq!(built(&cmd), before);
            std::fs::remove_file(&file).unwrap();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_login_file_that_cannot_be_ruled_out_refuses() {
        let dir = scratch();
        let not_a_dir = dir.join("file");
        std::fs::write(&not_a_dir, "").unwrap();
        let mut cmd = with_real_credentials();
        assert!(apply_claude(&mut cmd, &endpoint(CredentialKind::ApiKey), &not_a_dir).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The stream-json driver, used by builds without ACP.
    #[cfg(feature = "harness-claude")]
    #[test]
    fn the_direct_claude_driver_applies_the_same_settings() {
        use crate::harness::driver::HarnessDriver;
        let dir = scratch();
        let spec = crate::harness::SpawnSpec {
            node_id: uuid::Uuid::nil(),
            node_name: "test".into(),
            model: None,
            prompt_file: dir.join("prompt"),
            mcp_config: None,
            resume: None,
            config_dir: dir.clone(),
            cwd: dir.clone(),
        };
        let mut cmd = with_real_credentials();
        crate::harness::claude::ClaudeDriver
            .apply_provider(&mut cmd, &endpoint(CredentialKind::ApiKey), &spec)
            .unwrap();
        assert_eq!(built(&cmd)["ANTHROPIC_API_KEY"], PLACEHOLDER);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_settings_layer_pins_the_route_and_holds_no_secret() {
        for (kind, slot) in [
            (CredentialKind::ApiKey, "ANTHROPIC_API_KEY"),
            (CredentialKind::OAuthBearer, "CLAUDE_CODE_OAUTH_TOKEN"),
        ] {
            let settings = claude_settings(&endpoint(kind));
            let env = settings["env"].as_object().unwrap();
            assert_eq!(env["ANTHROPIC_BASE_URL"], "http://127.0.0.1:4100");
            assert_eq!(env["CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"], "1");
            assert_eq!(env["CLAUDE_CODE_USE_BEDROCK"], "");
            // Pinning the slot would mean writing the placeholder here.
            assert!(!env.contains_key(slot));
            assert!(!settings.to_string().contains(PLACEHOLDER));
        }
    }

    /// The egress regression runs the real adapter with what this file lists,
    /// so the file must say what the driver does.
    #[test]
    fn the_egress_regression_sets_what_the_driver_sets() {
        let route: serde_json::Value =
            serde_json::from_str(include_str!("claude_route.json")).unwrap();
        assert_eq!(route["credentials"], serde_json::json!(CLAUDE_CREDENTIALS));
        assert_eq!(
            route["other_providers"],
            serde_json::json!(CLAUDE_OTHER_PROVIDERS)
        );
        for (kind, name) in [
            (CredentialKind::ApiKey, "api_key"),
            (CredentialKind::OAuthBearer, "oauth_bearer"),
        ] {
            assert_eq!(route["slot"][name], claude_slot(kind));
            let endpoint = endpoint(kind);
            let mut fixed: serde_json::Map<String, serde_json::Value> = claude_route(&endpoint)
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.into()))
                .collect();
            assert_eq!(
                fixed.remove("ANTHROPIC_BASE_URL"),
                Some(endpoint.base_url.clone().into())
            );
            assert_eq!(route["fixed"], serde_json::Value::Object(fixed));
        }
    }

    #[test]
    fn the_placeholder_does_not_print() {
        let shown = format!("{:?}", endpoint(CredentialKind::ApiKey));
        assert!(!shown.contains(PLACEHOLDER), "{shown}");
        assert!(shown.contains("<redacted>"), "{shown}");
    }
}
