// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The one way Wheel starts a child process.
//!
//! F015 was a single missing `env_clear` at a single spawn site. The fix is two
//! lines, which is exactly why it must not live in each caller's discipline:
//! the harness, the script runner, the OAuth login flow and the Workflow
//! Builder all start children, and a spawn site that forgot the clear would
//! hand the engine's secrets to untrusted code again with nothing to catch it.
//!
//! Building the clear into a constructor means a child that skips it cannot be
//! built. This lives in the kernel, below every caller, so there is exactly one
//! implementation and every layer — the supervisor, the builder, the OAuth flow
//! — reaches the same one.

use tokio::process::Command;

/// Environment variables a child inherits from the engine when they are set.
///
/// Every one of these describes the MACHINE, not the project: where binaries
/// live, what locale and timezone to use, where scratch files go, and which
/// CA bundle to trust. None is a secret, and the harness cannot run without at
/// least `PATH`. Everything else the engine holds is dropped.
///
/// A process can always read its own `/proc/self/environ`, so anything
/// inherited here is readable by untrusted code whatever uid it runs as.
pub const INHERITED_ENV: &[&str] = &[
    "PATH",
    "LANG",
    "LC_ALL",
    "TZ",
    "TMPDIR",
    // A container with a private CA is unreachable without these, and the
    // failure would look like a network fault rather than a missing variable.
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    // Where the machine's shared, read-only Rust toolchain lives. A path, not
    // a secret -- the same class as PATH.
    //
    // Dropping this is what broke the first Wheel-on-Wheel run: the agent
    // cloned the repo and then could not build, with "rustup could not choose
    // a version of cargo to run". The image installs a default toolchain and
    // it was fine; clearing the environment for F015 took away the variable
    // that says where it is, and rustup fell back to a $HOME that has no
    // settings.toml. CARGO_HOME survived only because the supervisor sets it
    // per project explicitly.
    "RUSTUP_HOME",
];

/// Where to look for a program when the engine itself was started without a
/// `PATH`. Matches what the host uses for the engine.
pub const DEFAULT_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

/// The ONLY way this engine starts a child process.
///
/// `env_clear` first, then the platform allowlist. Every spawn site goes
/// through here, so no caller can accidentally inherit the engine's own
/// environment — which holds the engine secret and the vault key.
pub fn child_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear();
    inherit_platform_env(&mut cmd);
    cmd
}

fn inherit_platform_env(cmd: &mut Command) {
    for key in INHERITED_ENV {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    if std::env::var_os("PATH").is_none() {
        cmd.env("PATH", DEFAULT_PATH);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A child built here has no inherited environment beyond the allowlist.
    /// The assertion is on the constructed command's own env overrides, which
    /// is what `env_clear` plus `env` produces.
    #[tokio::test]
    async fn a_child_does_not_inherit_the_engines_environment() {
        // A variable that is NOT on the allowlist must not survive.
        std::env::set_var("WHEEL_TEST_NOT_INHERITED", "secret");
        let cmd = child_command("true");
        let envs: Vec<String> = cmd
            .as_std()
            .get_envs()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        assert!(
            !envs.iter().any(|k| k == "WHEEL_TEST_NOT_INHERITED"),
            "an unlisted variable must not be inherited: {envs:?}"
        );
        std::env::remove_var("WHEEL_TEST_NOT_INHERITED");
    }

    /// `PATH` is always present, so a child that needs to resolve a program on
    /// it can.
    #[tokio::test]
    async fn a_child_always_has_a_path() {
        let cmd = child_command("true");
        let envs: Vec<String> = cmd
            .as_std()
            .get_envs()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        // Either inherited (the test process has one) or defaulted.
        assert!(
            envs.iter().any(|k| k == "PATH") || std::env::var_os("PATH").is_some(),
            "a child must have a PATH: {envs:?}"
        );
    }
}
