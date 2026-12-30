// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Validation shared by the engine and the API so the two cannot disagree
//! about what a legal node config is.

use crate::extension::{ExtensionConfig, MAX_EXTENSION_SETTINGS_BYTES};
use crate::{
    node::{EndpointConfig, NodeConfig, ScriptConfig, TableConfig},
    tool::{Fill, FillMode, ToolConfig},
};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("endpoint path must start with '/'")]
    PathNotAbsolute,
    #[error("endpoint path must not contain '..'")]
    PathTraversal,
    #[error("endpoint path must not contain a query string or fragment")]
    PathHasQuery,
    #[error("endpoint path is too long (max {max})")]
    PathTooLong { max: usize },
    #[error("table must have at least one column")]
    NoColumns,
    #[error("duplicate column name {0:?}")]
    DuplicateColumn(String),
    #[error("column name {0:?} is reserved: every table has an implicit `key TEXT` primary key")]
    ReservedColumn(String),
    #[error("table may have at most {max} columns")]
    TooManyColumns { max: usize },
    #[error("script source must not be empty")]
    EmptyScript,
    #[error("script timeout must be between 1 and {max} seconds")]
    BadTimeout { max: u32 },
    #[error("mcp transport 'stdio' requires 'command'")]
    McpMissingCommand,
    #[error("mcp transport 'http' requires 'url'")]
    McpMissingUrl,
    #[error("mcp url must be http:// or https://")]
    McpBadUrl,
    #[error("extension settings are too large (max {max} bytes)")]
    ExtensionSettingsTooLarge { max: usize },
    #[error("extension settings version starts at 1")]
    ExtensionVersionZero,
    #[error("duplicate vault key {0:?}")]
    DuplicateVaultKey(String),
    #[error("vault key {0:?} is not a valid environment variable name")]
    BadVaultKey(String),
    #[error("workspace path must be relative, with no '..' or absolute segments")]
    BadWorkspacePath,
    #[error("two workspaces have the path {0:?}")]
    DuplicateWorkspacePath(String),
    #[error("workspace path {0:?} may not go through a .git directory")]
    GitDirWorkspacePath(String),
    #[error("workspace {field} may not contain the character U+{code_point:04X}")]
    ForbiddenWorkspaceCharacter {
        field: &'static str,
        code_point: u32,
    },
    #[error("workspace git url must be http(s):// or file:// — an ssh URL cannot authenticate from the credential helper and would hang on a key prompt")]
    BadWorkspaceUrl,
    #[error("workspace git url must not contain credentials: put the token in a vault, never in a URL that is written to .git/config")]
    CredentialInWorkspaceUrl,
    #[error("agent system_prompt is too long (max {max} bytes)")]
    SystemPromptTooLong { max: usize },
    #[error("tool base_url must be an absolute http:// or https:// URL")]
    ToolBadBaseUrl,
    #[error("tool base_url host {0:?} is not reachable: private, loopback or internal addresses are denied")]
    ToolDeniedHost(String),
    #[error("duplicate tool operation id {0:?}")]
    DuplicateOperation(String),
    #[error("tool operation id {0:?} must match ^[a-zA-Z0-9_][a-zA-Z0-9_-]*$")]
    BadOperationId(String),
    #[error("tool operation {0:?} path must start with '/'")]
    ToolBadPath(String),
    #[error("field {0:?} has fill mode 'static' but no value")]
    StaticFillMissingValue(String),
    #[error("field {0:?} has fill mode 'vault' but vault_ref is missing or not '<vault>/<key>'")]
    BadVaultRef(String),
    #[error("ctx markdown is too long (max {max} bytes)")]
    CtxTooLong { max: usize },
}

pub const MAX_ENDPOINT_PATH: usize = 512;
pub const MAX_TABLE_COLUMNS: usize = 64;
pub const MAX_SCRIPT_TIMEOUT_SECS: u32 = 300;
pub const MAX_SYSTEM_PROMPT: usize = 128 * 1024;

/// Endpoint paths become public URLs (`/p/<project>/<path>`) and are matched
/// against incoming requests, so they must be unambiguous and must not escape
/// their prefix.
pub fn validate_endpoint_path(path: &str) -> Result<(), ConfigError> {
    if !path.starts_with('/') {
        return Err(ConfigError::PathNotAbsolute);
    }
    if path.len() > MAX_ENDPOINT_PATH {
        return Err(ConfigError::PathTooLong {
            max: MAX_ENDPOINT_PATH,
        });
    }
    if path.contains('?') || path.contains('#') {
        return Err(ConfigError::PathHasQuery);
    }
    // Reject `..` as a whole path segment. A literal `..` inside a longer
    // segment (e.g. `/a..b`) is harmless, but segment-wise traversal is not.
    if path.split('/').any(|seg| seg == "..") {
        return Err(ConfigError::PathTraversal);
    }
    Ok(())
}

fn validate_table(cfg: &TableConfig) -> Result<(), ConfigError> {
    if cfg.columns.is_empty() {
        return Err(ConfigError::NoColumns);
    }
    if cfg.columns.len() > MAX_TABLE_COLUMNS {
        return Err(ConfigError::TooManyColumns {
            max: MAX_TABLE_COLUMNS,
        });
    }
    let mut seen = std::collections::BTreeSet::new();
    for c in &cfg.columns {
        // Every table node has an implicit `key TEXT PRIMARY KEY` (§3), which
        // `wheel write <table>/<row>` upserts on. A user column of the same
        // name would collide in the generated DDL.
        if c.name.as_str() == crate::TABLE_KEY_COLUMN {
            return Err(ConfigError::ReservedColumn(c.name.to_string()));
        }
        if !seen.insert(c.name.as_str()) {
            return Err(ConfigError::DuplicateColumn(c.name.to_string()));
        }
    }
    Ok(())
}

fn validate_script(cfg: &ScriptConfig) -> Result<(), ConfigError> {
    if cfg.source.trim().is_empty() {
        return Err(ConfigError::EmptyScript);
    }
    let t = cfg.timeout_secs();
    if t == 0 || t > MAX_SCRIPT_TIMEOUT_SECS {
        return Err(ConfigError::BadTimeout {
            max: MAX_SCRIPT_TIMEOUT_SECS,
        });
    }
    Ok(())
}

fn validate_endpoint(cfg: &EndpointConfig) -> Result<(), ConfigError> {
    validate_endpoint_path(&cfg.path)
}

/// Vault keys are exported as environment variables into agent children, so
/// they must be legal env var names — otherwise they would either be silently
/// dropped or, worse, allow smuggling extra assignments.
fn validate_vault_key(key: &str) -> Result<(), ConfigError> {
    let ok = !key.is_empty()
        && !key.chars().next().unwrap().is_ascii_digit()
        && key
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    if ok {
        Ok(())
    } else {
        Err(ConfigError::BadVaultKey(key.to_string()))
    }
}

fn validate_extension(c: &ExtensionConfig) -> Result<(), ConfigError> {
    if c.version == 0 {
        return Err(ConfigError::ExtensionVersionZero);
    }
    let bytes = serde_json::to_vec(&c.settings).map_or(usize::MAX, |v| v.len());
    if bytes > MAX_EXTENSION_SETTINGS_BYTES {
        return Err(ConfigError::ExtensionSettingsTooLarge {
            max: MAX_EXTENSION_SETTINGS_BYTES,
        });
    }
    Ok(())
}

/// Validate a node's config. Called by the engine on create and patch, and by
/// the API before it forwards.
pub fn validate_config(cfg: &NodeConfig) -> Result<(), ConfigError> {
    validate_config_with(cfg, &[])
}

/// As [`validate_config`], honouring an SSRF allowlist for `tool` nodes.
///
/// `allow_hosts` is the engine's `WHEEL_TOOL_ALLOW_HOST` (exact `host:port`).
/// It is empty in production — the engine refuses to boot with one set — so
/// this is the same function with the same answers there.
pub fn validate_config_with(cfg: &NodeConfig, allow_hosts: &[String]) -> Result<(), ConfigError> {
    match cfg {
        NodeConfig::Agent(a) => {
            if a.system_prompt.len() > MAX_SYSTEM_PROMPT {
                return Err(ConfigError::SystemPromptTooLong {
                    max: MAX_SYSTEM_PROMPT,
                });
            }
            validate_workspaces(&a.workspaces)
        }
        NodeConfig::Ctx(c) => {
            // `wheel write <ctx>` (POST /v1/cli/write) already caps this at
            // MAX_VALUE_BYTES (`cli_routes.rs`), so the public-ingress path an
            // agent uses is already bounded. `PATCH /v1/nodes/:id` -- owner-
            // authenticated only, but ALSO the route an unrelated authz bug
            // could reach without ever touching an agent's own boundary -- had
            // no check at all. An oversized ctx is re-injected into every
            // wired agent's system prompt on every start (§3 CLI grammar), so
            // the failure mode here is a self-inflicted cost/DoS blowup, not a
            // confidentiality one -- but it is enforced at the ONE place both
            // callers already go through, so the two paths cannot drift again.
            if c.markdown.len() > crate::MAX_VALUE_BYTES {
                return Err(ConfigError::CtxTooLong {
                    max: crate::MAX_VALUE_BYTES,
                });
            }
            Ok(())
        }
        NodeConfig::Table(t) => validate_table(t),
        // Shape only. What the settings mean is for the engine's registered kind to judge.
        NodeConfig::Extension(c) => validate_extension(c),
        NodeConfig::Endpoint(e) => validate_endpoint(e),
        NodeConfig::Script(s) => validate_script(s),
        NodeConfig::Mcp(m) => {
            use crate::node::McpConfig;
            // The enum already makes "stdio has no url" structural; what is
            // left is that the present field is non-empty and well-formed.
            match m {
                McpConfig::Stdio { command, .. } => {
                    if command.trim().is_empty() {
                        return Err(ConfigError::McpMissingCommand);
                    }
                }
                McpConfig::Http { url, .. } => {
                    if url.trim().is_empty() {
                        return Err(ConfigError::McpMissingUrl);
                    }
                    if !(url.starts_with("http://") || url.starts_with("https://")) {
                        return Err(ConfigError::McpBadUrl);
                    }
                    // An MCP server URL is an outbound target like a tool's
                    // base_url, so the same SSRF pre-filter applies.
                    let host = crate::validate::url_host(url).unwrap_or_default();
                    if crate::tool::host_is_denied(&host) {
                        return Err(ConfigError::McpBadUrl);
                    }
                }
            }
            Ok(())
        }
        NodeConfig::Vault(v) => {
            let mut seen = std::collections::BTreeSet::new();
            for k in &v.keys {
                validate_vault_key(k)?;
                if !seen.insert(k.as_str()) {
                    return Err(ConfigError::DuplicateVaultKey(k.clone()));
                }
            }
            Ok(())
        }
        NodeConfig::Chest(_) => Ok(()),
        NodeConfig::Tool(t) => validate_tool(t, allow_hosts),
    }
}

fn validate_fill(field: &str, fill: &Fill) -> Result<(), ConfigError> {
    match fill.mode {
        FillMode::Static => {
            if fill.value.is_none() {
                return Err(ConfigError::StaticFillMissingValue(field.to_string()));
            }
        }
        FillMode::Vault => {
            let ok = fill
                .vault_ref
                .as_deref()
                .and_then(Fill::parse_vault_ref)
                .is_some();
            if !ok {
                return Err(ConfigError::BadVaultRef(field.to_string()));
            }
        }
        FillMode::Agent | FillMode::Hidden => {}
    }
    Ok(())
}

/// Extract the bare host from an `http(s)://` URL: no scheme, no userinfo, no
/// port, IPv6 literals unbracketed. Shared by tool `base_url` and mcp `url`,
/// which are both outbound targets subject to the same SSRF pre-filter.
/// The host AND the port a URL addresses, defaulting by scheme.
///
/// The allowlist is keyed on `host:port`, so a check that only had the host
/// could not consult it — which is how the create-time check and the call-time
/// check came to disagree (ADVERSARY 027).
pub fn url_host_port(url: &str) -> Option<(String, u16)> {
    let (scheme_port, rest) = if let Some(r) = url.strip_prefix("https://") {
        (443u16, r)
    } else {
        (80u16, url.strip_prefix("http://")?)
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit('@').next().unwrap_or("");
    let (host, port) = if let Some(after) = authority.strip_prefix('[') {
        // `[::1]:8080`. The BRACKETS ARE KEPT, because the call path gets its
        // host from `reqwest::Url::host_str`, which keeps them — and the
        // allowlist is matched as `host:port` on both sides. Stripping them
        // here made an entry that permitted creation fail to permit the call,
        // which is ADVERSARY 027 recurring in a narrower place. A test pins
        // the two parsers together.
        let (h, tail) = after.split_once(']')?;
        let port = tail
            .strip_prefix(':')
            .map(|p| p.parse().ok())
            .unwrap_or(Some(scheme_port))?;
        (format!("[{h}]"), port)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse().ok()?),
            None => (authority.to_string(), scheme_port),
        }
    };
    if host.is_empty() {
        None
    } else {
        Some((host, port))
    }
}

pub fn url_host(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or("");
    let host_only = if host.starts_with('[') {
        host.split(']')
            .next()
            .unwrap_or(host)
            .trim_start_matches('[')
    } else {
        host.split(':').next().unwrap_or(host)
    };
    if host_only.is_empty() {
        None
    } else {
        Some(host_only.to_string())
    }
}

fn validate_tool(cfg: &ToolConfig, allow_hosts: &[String]) -> Result<(), ConfigError> {
    let (host, port) = url_host_port(&cfg.base_url).ok_or(ConfigError::ToolBadBaseUrl)?;
    // ADVERSARY 027. The allowlist was honoured when a call was MADE but not
    // when the node was created, so an allowlisted loopback target could never
    // be configured through the API — the feature existed and was unusable.
    // Both checks now consult it, and both still refuse in production, where
    // the list is empty because the engine will not boot with one.
    let allowed = allow_hosts.iter().any(|t| *t == format!("{host}:{port}"));
    if !allowed && crate::tool::host_is_denied(&host) {
        return Err(ConfigError::ToolDeniedHost(host));
    }

    let mut seen = std::collections::BTreeSet::new();
    for op in &cfg.operations {
        let id_ok = !op.id.is_empty()
            && op
                .id
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
            && op
                .id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if !id_ok {
            return Err(ConfigError::BadOperationId(op.id.clone()));
        }
        if !seen.insert(op.id.as_str()) {
            return Err(ConfigError::DuplicateOperation(op.id.clone()));
        }
        if !op.path.starts_with('/') {
            return Err(ConfigError::ToolBadPath(op.id.clone()));
        }
        if op.path.split('/').any(|seg| seg == "..") {
            return Err(ConfigError::PathTraversal);
        }
        for p in &op.params {
            validate_fill(&format!("{}.{}", op.id, p.name), &p.fill)?;
        }
    }
    Ok(())
}

/// A workspace is a directory the engine creates and a repository it clones, so
/// both halves are attacker-reachable in the way §2 means: an agent that can
/// place or update a node writes this config, and an agent is untrusted code.
/// Control, format, separator and filler characters make a value read as
/// something other than what git and the filesystem are given.
fn is_hidden(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{115F}' | '\u{1160}'
            | '\u{17B4}' | '\u{17B5}' | '\u{180E}' | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206F}'
            | '\u{3164}' | '\u{FEFF}' | '\u{FFA0}' | '\u{FFF9}'..='\u{FFFB}'
            | '\u{E0000}'..='\u{E007F}')
}

fn refuse_characters(
    field: &'static str,
    value: &str,
    forbidden: impl Fn(char) -> bool,
) -> Result<(), ConfigError> {
    match value.chars().find(|c| forbidden(*c)) {
        Some(c) => Err(ConfigError::ForbiddenWorkspaceCharacter {
            field,
            code_point: c.into(),
        }),
        None => Ok(()),
    }
}

/// Returns the normalised path.
pub fn validate_workspace(ws: &crate::node::Workspace) -> Result<String, ConfigError> {
    refuse_characters("path", &ws.path, is_hidden)?;
    if let Some(git) = &ws.git {
        // Nothing but printable ASCII, so no lookalike host or vault name.
        let not_printable_ascii = |c: char| !c.is_ascii_graphic();
        refuse_characters("url", &git.url, not_printable_ascii)?;
        if let Some(git_ref) = &git.git_ref {
            refuse_characters("ref", git_ref, is_hidden)?;
        }
        if let Some(vault_ref) = &git.vault_ref {
            refuse_characters("vault_ref", vault_ref, not_printable_ascii)?;
        }
    }

    // Same rules as a chest key: relative, no traversal, no absolute paths.
    let path = normalize_chest_key(&ws.path).map_err(|_| ConfigError::BadWorkspacePath)?;
    if path.split('/').any(|s| s.eq_ignore_ascii_case(".git")) {
        return Err(ConfigError::GitDirWorkspacePath(path));
    }

    let Some(git) = &ws.git else {
        return Ok(path);
    };

    // A URL carrying `user:password@` is the exact shape that put a live PAT
    // in a `.git/config` on the production volume (finding 036). Accepting one
    // here would write it to disk again by a different route, so it is refused
    // rather than stripped: silently rewriting a credential the user supplied
    // teaches them it was fine to supply.
    let after_scheme = git
        .url
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or("");
    if let Some((userinfo, _)) = after_scheme.split_once('@') {
        if !userinfo.contains('/') {
            return Err(ConfigError::CredentialInWorkspaceUrl);
        }
    }

    // `ssh://` and `git@host:path` cannot authenticate through the askpass
    // helper — git would prompt for a key and hang on a tty that is not there,
    // which reads to an operator as a stuck clone rather than a refused one.
    if !(git.url.starts_with("https://")
        || git.url.starts_with("http://")
        || git.url.starts_with("file://"))
    {
        return Err(ConfigError::BadWorkspaceUrl);
    }
    Ok(path)
}

/// Every rule an agent's workspaces must meet, each alone and together. A stored
/// config is not re-validated on load, so whatever acts on one calls this.
pub fn validate_workspaces(workspaces: &[crate::node::Workspace]) -> Result<(), ConfigError> {
    let mut paths = std::collections::HashSet::new();
    for ws in workspaces {
        let path = validate_workspace(ws)?;
        if !paths.insert(path.clone()) {
            return Err(ConfigError::DuplicateWorkspacePath(path));
        }
    }
    Ok(())
}

/// Normalise and validate a chest blob key: relative, no `..`, no absolute
/// paths, no backslashes, no empty or dot segments.
pub fn normalize_chest_key(key: &str) -> Result<String, ConfigError> {
    if key.starts_with('/') || key.contains('\\') || key.contains('\0') {
        return Err(ConfigError::PathTraversal);
    }
    let mut out: Vec<&str> = Vec::new();
    for seg in key.split('/') {
        match seg {
            "" | "." => continue,
            ".." => return Err(ConfigError::PathTraversal),
            s => out.push(s),
        }
    }
    if out.is_empty() {
        return Err(ConfigError::PathTraversal);
    }
    Ok(out.join("/"))
}
