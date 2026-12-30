// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Which environment variable names a vault may supply
//! (docs/plans/vault-secrets-stay-local.md §2.2).

/// Names the engine sets on a child or relies on. A vault that set one could
/// redirect the isolation the engine arranges. A test holds this to be a
/// superset of what the spawn code sets.
const ENGINE_SET: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "SHELL",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "TZ",
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
    "CLAUDE_CODE_OAUTH_SCOPES",
    "CODEX_HOME",
    "IS_SANDBOX",
    "CARGO_HOME",
    "CARGO_TARGET_DIR",
    "RUSTUP_HOME",
    "PNPM_HOME",
    "XDG_DATA_HOME",
    "NPM_CONFIG_CACHE",
    "PLAYWRIGHT_BROWSERS_PATH",
    "PUPPETEER_CACHE_DIR",
    "UV_CACHE_DIR",
    "PIP_CACHE_DIR",
];

/// Names that change how a process loads code or reads its configuration.
const LOADING: &[&str] = &[
    "PERLLIB",
    "RUBYOPT",
    "RUBYLIB",
    "JAVA_TOOL_OPTIONS",
    "_JAVA_OPTIONS",
    "BASH_ENV",
    "ENV",
    "IFS",
    "SHELLOPTS",
    "GLIBC_TUNABLES",
    "GCONV_PATH",
    "LOCALDOMAIN",
    "HOSTALIASES",
    "RES_OPTIONS",
];

const LOADING_PREFIXES: &[&str] = &[
    "LD_", "DYLD_", "NODE_", "PYTHON", "PERL5", "GIT_", "SSH_", "MALLOC_",
];

/// Names that change what TLS a process trusts or where its traffic goes.
const ROUTING: &[&str] = &[
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "CURL_CA_BUNDLE",
    "REQUESTS_CA_BUNDLE",
    "NODE_EXTRA_CA_CERTS",
    "ANTHROPIC_BASE_URL",
    "OPENAI_BASE_URL",
];

/// One reason names are reserved, and every way a name can match it.
#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct ReservedRule {
    pub id: &'static str,
    pub reason: &'static str,
    pub names: &'static [&'static str],
    pub prefixes: &'static [&'static str],
    /// Matched whatever the case: programs honour `http_proxy` as readily as
    /// `HTTP_PROXY`.
    pub suffixes_any_case: &'static [&'static str],
}

/// The whole reserved list, in the order it is judged. Exported to
/// `docs/schema/reserved-env.json` for the web client.
pub const RESERVED_ENV_RULES: [ReservedRule; 3] = [
    ReservedRule {
        id: "engine_set",
        reason: "the engine sets or relies on it",
        names: ENGINE_SET,
        prefixes: &["WHEEL_"],
        suffixes_any_case: &[],
    },
    ReservedRule {
        id: "loading",
        reason: "it changes how a process loads code or configuration",
        names: LOADING,
        prefixes: LOADING_PREFIXES,
        suffixes_any_case: &[],
    },
    ReservedRule {
        id: "routing",
        reason: "it changes where traffic goes or what TLS is trusted",
        names: ROUTING,
        prefixes: &[],
        suffixes_any_case: &["_PROXY"],
    },
];

/// Why no vault may supply `name`, in a `read` or an `inject` wire.
pub fn reserved_env_name(name: &str) -> Option<&'static str> {
    let upper = name.to_ascii_uppercase();
    RESERVED_ENV_RULES
        .iter()
        .find(|rule| {
            rule.names.contains(&name)
                || rule.prefixes.iter().any(|p| name.starts_with(p))
                || rule.suffixes_any_case.iter().any(|s| upper.ends_with(s))
        })
        .map(|rule| rule.reason)
}

/// Whether `name` is a well-formed injected variable name:
/// `^[A-Z_][A-Z0-9_]*$`.
pub fn valid_env_name(name: &str) -> bool {
    let start = |b: u8| b.is_ascii_uppercase() || b == b'_';
    name.bytes().next().is_some_and(start) && name.bytes().all(|b| start(b) || b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_listed_name_and_prefix_is_reserved() {
        for name in ENGINE_SET.iter().chain(LOADING).chain(ROUTING) {
            assert!(reserved_env_name(name).is_some(), "{name}");
        }
        for prefix in LOADING_PREFIXES.iter().chain(&["WHEEL_"]) {
            assert!(
                reserved_env_name(&format!("{prefix}X")).is_some(),
                "{prefix}"
            );
        }
        for name in ["HTTPS_PROXY", "https_proxy", "NO_PROXY", "ALL_PROXY"] {
            assert!(reserved_env_name(name).is_some(), "{name}");
        }
    }

    #[test]
    fn ordinary_secrets_are_not_reserved() {
        for name in [
            "ANTHROPIC_API_KEY",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CODEX_API_KEY",
            "CODEX_AUTH_JSON",
            "GITHUB_TOKEN",
            "GH_TOKEN",
            "DATABASE_URL",
            "PATHS",
            "database_url",
        ] {
            assert_eq!(reserved_env_name(name), None, "{name}");
        }
    }

    #[test]
    fn a_well_formed_name_is_upper_case_digits_and_underscores() {
        for name in ["A", "_", "A1_B", "_9"] {
            assert!(valid_env_name(name), "{name}");
        }
        for name in ["", "1A", "a", "A-B", "A B", "A=B", "Ä"] {
            assert!(!valid_env_name(name), "{name}");
        }
    }
}
