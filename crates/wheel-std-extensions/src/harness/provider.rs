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
    for key in CLAUDE_CREDENTIALS {
        cmd.env_remove(key);
    }
    let slot = match endpoint.kind {
        CredentialKind::ApiKey => "ANTHROPIC_API_KEY",
        CredentialKind::OAuthBearer => "CLAUDE_CODE_OAUTH_TOKEN",
    };
    cmd.env(slot, endpoint.placeholder.expose());
    cmd.env("ANTHROPIC_BASE_URL", &endpoint.base_url);
    // Without this the CLI also calls the provider directly, past the base URL.
    cmd.env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1");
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
    fn the_placeholder_does_not_print() {
        let shown = format!("{:?}", endpoint(CredentialKind::ApiKey));
        assert!(!shown.contains(PLACEHOLDER), "{shown}");
        assert!(shown.contains("<redacted>"), "{shown}");
    }
}
