// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Every rejection `validate_config` makes.
//!
//! These are not shape checks — the JSON schema already refuses a malformed
//! config, and anything the schema catches is uninteresting here. What is left
//! is the set of configs that are perfectly well-formed JSON and still must not
//! exist: a path that escapes its prefix, a vault key that could smuggle a
//! second environment assignment, a tool pointed at the host's own network, a
//! column that would collide with the implicit primary key. Each one is a
//! decision the type system cannot make, so each one needs a test.

use wheel_board::{
    validate::{
        normalize_chest_key, url_host, validate_config, validate_endpoint_path, ConfigError,
        MAX_ENDPOINT_PATH, MAX_SCRIPT_TIMEOUT_SECS, MAX_SYSTEM_PROMPT, MAX_TABLE_COLUMNS,
    },
    validate_workspaces, AgentConfig, ChestConfig, Column, ColumnType, CtxConfig, EndpointConfig,
    HttpMethod, McpConfig, NodeConfig, ResponseMode, ScriptConfig, ScriptLanguage, TableConfig,
    VaultConfig, Workspace, MAX_VALUE_BYTES,
};

fn col(name: &str) -> Column {
    Column {
        name: wheel_board::Ident::new(name).expect("valid ident"),
        column_type: ColumnType::Text,
    }
}

fn table(cols: &[&str]) -> NodeConfig {
    NodeConfig::Table(TableConfig {
        columns: cols.iter().map(|c| col(c)).collect(),
    })
}

fn endpoint(path: &str) -> NodeConfig {
    NodeConfig::Endpoint(EndpointConfig {
        method: HttpMethod::Post,
        path: path.to_string(),
        response_mode: ResponseMode::Ack,
        auth: Default::default(),
    })
}

fn script(source: &str, timeout: Option<u32>) -> NodeConfig {
    NodeConfig::Script(ScriptConfig {
        language: ScriptLanguage::Python,
        source: source.to_string(),
        timeout_secs: timeout,
    })
}

fn vault(keys: &[&str]) -> NodeConfig {
    NodeConfig::Vault(VaultConfig {
        keys: keys.iter().map(|k| k.to_string()).collect(),
    })
}

// --- endpoint paths --------------------------------------------------------
//
// These become public URLs at /p/<project>/<path>, so a path that escapes its
// prefix escapes the project.

#[test]
fn an_endpoint_path_must_be_absolute() {
    assert_eq!(
        validate_endpoint_path("hooks/github"),
        Err(ConfigError::PathNotAbsolute)
    );
    assert!(validate_endpoint_path("/hooks/github").is_ok());
}

#[test]
fn traversal_is_rejected_segment_wise_not_by_substring() {
    for bad in ["/..", "/../etc", "/a/../b", "/a/b/..", "/../"] {
        assert_eq!(
            validate_endpoint_path(bad),
            Err(ConfigError::PathTraversal),
            "{bad:?} escapes its prefix and must be refused"
        );
    }
    // ...but `..` inside a segment is just characters, and refusing it would
    // reject legitimate paths for looking alarming.
    for ok in ["/a..b", "/..b", "/a..", "/v1/file..txt"] {
        assert!(
            validate_endpoint_path(ok).is_ok(),
            "{ok:?} does not traverse and must be allowed"
        );
    }
}

#[test]
fn a_path_may_not_carry_a_query_or_fragment() {
    // Routing matches on the path alone; a query here would either be ignored
    // silently or make two endpoints indistinguishable.
    assert_eq!(
        validate_endpoint_path("/hook?token=x"),
        Err(ConfigError::PathHasQuery)
    );
    assert_eq!(
        validate_endpoint_path("/hook#frag"),
        Err(ConfigError::PathHasQuery)
    );
}

#[test]
fn an_over_long_path_is_refused_at_the_boundary() {
    let ok = format!("/{}", "a".repeat(MAX_ENDPOINT_PATH - 1));
    assert_eq!(ok.len(), MAX_ENDPOINT_PATH);
    assert!(
        validate_endpoint_path(&ok).is_ok(),
        "the limit is inclusive"
    );

    let too_long = format!("/{}", "a".repeat(MAX_ENDPOINT_PATH));
    assert_eq!(
        validate_endpoint_path(&too_long),
        Err(ConfigError::PathTooLong {
            max: MAX_ENDPOINT_PATH
        })
    );
}

#[test]
fn endpoint_config_validation_goes_through_the_path_rules() {
    assert_eq!(
        validate_config(&endpoint("relative")),
        Err(ConfigError::PathNotAbsolute)
    );
    assert!(validate_config(&endpoint("/ok")).is_ok());
}

// --- tables ----------------------------------------------------------------

#[test]
fn a_table_needs_at_least_one_column() {
    assert_eq!(validate_config(&table(&[])), Err(ConfigError::NoColumns));
}

#[test]
fn the_implicit_primary_key_column_may_not_be_redefined() {
    // Every table has an implicit `key TEXT PRIMARY KEY` that
    // `wheel write <table>/<row>` upserts on; a user column of the same name
    // would collide in the generated DDL.
    assert_eq!(
        validate_config(&table(&["key"])),
        Err(ConfigError::ReservedColumn("key".into()))
    );
}

#[test]
fn duplicate_columns_are_refused() {
    assert_eq!(
        validate_config(&table(&["a", "b", "a"])),
        Err(ConfigError::DuplicateColumn("a".into()))
    );
}

#[test]
fn the_column_ceiling_is_enforced_at_the_boundary() {
    let names: Vec<String> = (0..MAX_TABLE_COLUMNS).map(|i| format!("c{i}")).collect();
    let refs: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
    assert!(
        validate_config(&table(&refs)).is_ok(),
        "the limit is inclusive"
    );

    let names: Vec<String> = (0..=MAX_TABLE_COLUMNS).map(|i| format!("c{i}")).collect();
    let refs: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
    assert_eq!(
        validate_config(&table(&refs)),
        Err(ConfigError::TooManyColumns {
            max: MAX_TABLE_COLUMNS
        })
    );
}

// --- scripts ---------------------------------------------------------------

#[test]
fn an_empty_script_is_refused_including_one_that_is_only_whitespace() {
    for empty in ["", "   ", "\n\t\n"] {
        assert_eq!(
            validate_config(&script(empty, None)),
            Err(ConfigError::EmptyScript),
            "{empty:?} is not a script"
        );
    }
}

#[test]
fn a_script_timeout_must_be_inside_the_documented_range() {
    assert_eq!(
        validate_config(&script("print(1)", Some(0))),
        Err(ConfigError::BadTimeout {
            max: MAX_SCRIPT_TIMEOUT_SECS
        }),
        "a zero timeout would mean the script can never finish in time"
    );
    assert_eq!(
        validate_config(&script("print(1)", Some(MAX_SCRIPT_TIMEOUT_SECS + 1))),
        Err(ConfigError::BadTimeout {
            max: MAX_SCRIPT_TIMEOUT_SECS
        })
    );
    assert!(validate_config(&script("print(1)", Some(1))).is_ok());
    assert!(validate_config(&script("print(1)", Some(MAX_SCRIPT_TIMEOUT_SECS))).is_ok());
    // Absent means the default, which must itself be legal.
    assert!(validate_config(&script("print(1)", None)).is_ok());
}

// --- mcp -------------------------------------------------------------------

#[test]
fn an_mcp_stdio_server_needs_a_command() {
    let cfg = NodeConfig::Mcp(McpConfig::Stdio {
        command: "   ".into(),
        args: None,
        env: None,
    });
    assert_eq!(validate_config(&cfg), Err(ConfigError::McpMissingCommand));
}

#[test]
fn an_mcp_http_server_needs_a_real_url() {
    let http = |url: &str| {
        NodeConfig::Mcp(McpConfig::Http {
            url: url.to_string(),
            env: None,
        })
    };
    assert_eq!(
        validate_config(&http("  ")),
        Err(ConfigError::McpMissingUrl)
    );
    assert_eq!(
        validate_config(&http("ftp://example.com")),
        Err(ConfigError::McpBadUrl)
    );
    assert!(validate_config(&http("https://example.com/mcp")).is_ok());
}

/// An MCP url is an outbound target the engine will connect to, exactly like a
/// tool's base_url, so it gets the same SSRF pre-filter. Without this an `mcp`
/// node is a hole straight through the tool-node policy.
#[test]
fn an_mcp_url_may_not_point_at_the_hosts_own_network() {
    for denied in [
        "http://127.0.0.1:7000/mcp",
        "http://localhost/mcp",
        "http://10.0.0.5/mcp",
        "http://192.168.1.1/mcp",
        "http://169.254.169.254/latest/meta-data",
        "http://[::1]/mcp",
        "https://something.railway.internal/mcp",
    ] {
        let cfg = NodeConfig::Mcp(McpConfig::Http {
            url: denied.to_string(),
            env: None,
        });
        assert_eq!(
            validate_config(&cfg),
            Err(ConfigError::McpBadUrl),
            "{denied} must not be reachable from a tenant"
        );
    }
}

// --- vault keys ------------------------------------------------------------

/// Vault keys are exported as environment variables into agent children. A key
/// that is not a legal env var name is either silently dropped or a way to
/// smuggle a second assignment, so the charset is closed rather than filtered.
#[test]
fn a_vault_key_must_be_a_legal_environment_variable_name() {
    for bad in [
        "",
        "1LEADING_DIGIT",
        "lower_case",
        "HAS-DASH",
        "HAS SPACE",
        "HAS=EQUALS",
        "HAS\nNEWLINE",
        "PATH=/evil:x",
        "HAS.DOT",
    ] {
        assert_eq!(
            validate_config(&vault(&[bad])),
            Err(ConfigError::BadVaultKey(bad.to_string())),
            "{bad:?} is not a usable env var name"
        );
    }
    for ok in ["A", "API_KEY", "X2", "_LEADING_UNDERSCORE", "A_1_B"] {
        assert!(
            validate_config(&vault(&[ok])).is_ok(),
            "{ok:?} is a legal env var name"
        );
    }
}

#[test]
fn duplicate_vault_keys_are_refused() {
    assert_eq!(
        validate_config(&vault(&["A", "B", "A"])),
        Err(ConfigError::DuplicateVaultKey("A".into()))
    );
}

// --- agents ----------------------------------------------------------------

#[test]
fn a_system_prompt_has_a_ceiling_and_the_boundary_is_allowed() {
    let mut cfg = AgentConfig {
        system_prompt: "x".repeat(MAX_SYSTEM_PROMPT),
        ..Default::default()
    };
    assert!(validate_config(&NodeConfig::Agent(cfg.clone())).is_ok());

    cfg.system_prompt = "x".repeat(MAX_SYSTEM_PROMPT + 1);
    assert_eq!(
        validate_config(&NodeConfig::Agent(cfg)),
        Err(ConfigError::SystemPromptTooLong {
            max: MAX_SYSTEM_PROMPT
        })
    );
}

#[test]
fn configs_with_nothing_to_validate_are_accepted_rather_than_forgotten() {
    // chest has no constraints today. Asserting that explicitly means adding
    // one later breaks a test rather than passing silently.
    assert!(validate_config(&NodeConfig::Chest(ChestConfig::default())).is_ok());
}

// --- ctx ---------------------------------------------------------------
//
// ADVERSARY #1: `POST /v1/cli/write` (what an agent uses) already caps a ctx
// value at MAX_VALUE_BYTES, but `PATCH /v1/nodes/:id` -- owner-authenticated,
// but also the route an unrelated authz bug could reach without ever
// crossing an agent's own boundary -- had NOTHING enforcing it here, where
// both callers actually converge (`db::board::create`/`update`). An oversized
// ctx is re-injected into every wired agent's system prompt on every start,
// so an unbounded one is a self-inflicted cost/DoS lever, not a
// confidentiality gap.

#[test]
fn a_ctx_markdown_has_a_ceiling_and_the_boundary_is_allowed() {
    assert!(validate_config(&NodeConfig::Ctx(CtxConfig {
        markdown: String::new()
    }))
    .is_ok());

    assert!(validate_config(&NodeConfig::Ctx(CtxConfig {
        markdown: "x".repeat(MAX_VALUE_BYTES)
    }))
    .is_ok());

    assert_eq!(
        validate_config(&NodeConfig::Ctx(CtxConfig {
            markdown: "x".repeat(MAX_VALUE_BYTES + 1)
        })),
        Err(ConfigError::CtxTooLong {
            max: MAX_VALUE_BYTES
        })
    );
}

// --- url_host --------------------------------------------------------------
//
// The SSRF filter is only as good as the host it is given, so the parser that
// extracts it is security-relevant on its own.

#[test]
fn the_host_is_extracted_without_scheme_userinfo_or_port() {
    for (url, want) in [
        ("https://example.com/x", "example.com"),
        ("http://example.com:8080/x", "example.com"),
        ("https://user:pass@example.com/x", "example.com"),
        // userinfo is the classic disguise: everything before the LAST `@`.
        ("https://evil.com@127.0.0.1/x", "127.0.0.1"),
        ("https://a@b@127.0.0.1:80/x", "127.0.0.1"),
        ("https://[::1]:7000/x", "::1"),
        ("https://example.com", "example.com"),
        ("https://example.com?q=1", "example.com"),
        ("https://example.com#f", "example.com"),
    ] {
        assert_eq!(
            url_host(url).as_deref(),
            Some(want),
            "{url} should resolve to host {want}"
        );
    }
}

#[test]
fn a_url_with_no_usable_host_yields_none() {
    for bad in ["ftp://example.com", "example.com", "https://", "http://"] {
        assert_eq!(url_host(bad), None, "{bad:?} has no http(s) host");
    }
}

/// The disguise that matters: a URL whose visible host looks public but whose
/// real host is loopback must still be denied.
#[test]
fn userinfo_cannot_disguise_a_denied_host() {
    let cfg = NodeConfig::Mcp(McpConfig::Http {
        url: "https://totally-public.example.com@127.0.0.1:7000/mcp".into(),
        env: None,
    });
    assert_eq!(validate_config(&cfg), Err(ConfigError::McpBadUrl));
}

// --- chest keys ------------------------------------------------------------

#[test]
fn chest_keys_are_normalised_rather_than_merely_checked() {
    assert_eq!(normalize_chest_key("a/b.txt").unwrap(), "a/b.txt");
    assert_eq!(normalize_chest_key("./a//b.txt").unwrap(), "a/b.txt");
    assert_eq!(normalize_chest_key("a/./b").unwrap(), "a/b");
    assert_eq!(normalize_chest_key("a///b").unwrap(), "a/b");
}

#[test]
fn a_chest_key_may_not_escape_its_directory() {
    for bad in [
        "../secrets",
        "a/../../etc/passwd",
        "/etc/passwd",
        "..",
        "a/..",
        "",
        "/",
        "./",
        "a\\b",
        "a\0b",
    ] {
        assert_eq!(
            normalize_chest_key(bad),
            Err(ConfigError::PathTraversal),
            "{bad:?} must not resolve to a blob path"
        );
    }
}

/// Normalisation must not be a way to smuggle traversal past the check: the
/// result of normalising is what hits the filesystem, so it is what must be
/// safe.
#[test]
fn a_normalised_key_never_contains_a_traversal_segment() {
    for key in ["a/./b", "./x", "a//b/./c", "x/y/z"] {
        let out = normalize_chest_key(key).unwrap();
        assert!(
            !out.starts_with('/'),
            "{key:?} normalised to absolute {out:?}"
        );
        assert!(
            !out.split('/')
                .any(|s| s == ".." || s == "." || s.is_empty()),
            "{key:?} normalised to {out:?}, which still has a dot segment"
        );
    }
}

/// ADVERSARY 027: the SSRF allowlist at CREATE time.
mod allowlist_at_create {
    use wheel_board::{
        url_host_port, validate_config, validate_config_with, ConfigError, NodeConfig, ToolConfig,
        ToolFormat, ToolKind, ToolSource,
    };

    fn tool(base_url: &str) -> NodeConfig {
        NodeConfig::Tool(ToolConfig {
            kind: ToolKind::Http,
            source: ToolSource {
                format: ToolFormat::Manual,
                raw: String::new(),
                imported_at: wheel_board::Timestamp::now(),
            },
            base_url: base_url.into(),
            operations: vec![],
        })
    }

    /// The bug: the allowlist was honoured when a call was MADE but not when
    /// the node was created, so an allowlisted target could never be
    /// configured through the API. The feature existed and was unusable.
    #[test]
    fn an_allowlisted_target_can_be_configured() {
        let allow = vec!["127.0.0.1:8080".to_string()];
        assert!(validate_config_with(&tool("http://127.0.0.1:8080"), &allow).is_ok());
        // ...and a path on it, since base_url may carry one.
        assert!(validate_config_with(&tool("http://127.0.0.1:8080/v1"), &allow).is_ok());
    }

    /// It permits exactly what it names. A different address or port on the
    /// same machine is still refused — otherwise it is a switch, not a list.
    #[test]
    fn the_allowlist_does_not_widen_at_create_time_either() {
        let allow = vec!["127.0.0.1:8080".to_string()];
        for refused in [
            "http://127.0.0.2:8080",
            "http://127.0.0.1:9090",
            "http://127.0.0.1",      // port 80 by scheme, not 8080
            "http://localhost:8080", // a name is not the address it resolves to
            "http://169.254.169.254:8080",
            "http://10.0.0.5:8080",
        ] {
            assert!(
                matches!(
                    validate_config_with(&tool(refused), &allow),
                    Err(ConfigError::ToolDeniedHost(_))
                ),
                "{refused} must still be refused"
            );
        }
    }

    /// Production has no allowlist — the engine refuses to boot with one — so
    /// the plain entry point must answer exactly as it always did.
    #[test]
    fn without_an_allowlist_nothing_private_is_configurable() {
        for refused in [
            "http://127.0.0.1:8080",
            "http://localhost",
            "http://10.0.0.5",
            "http://169.254.169.254",
            "http://postgres.railway.internal:5432",
        ] {
            assert!(
                matches!(
                    validate_config(&tool(refused)),
                    Err(ConfigError::ToolDeniedHost(_))
                ),
                "{refused} must be refused with no allowlist"
            );
            assert!(validate_config_with(&tool(refused), &[]).is_err());
        }
        // A public base_url is unaffected either way.
        assert!(validate_config(&tool("https://api.example.com")).is_ok());
    }

    /// The allowlist is keyed on host:port, so the parse has to agree with the
    /// one `send` uses or the two checks disagree again — which IS 027.
    #[test]
    fn a_base_url_yields_the_same_host_and_port_the_call_path_uses() {
        assert_eq!(
            url_host_port("http://127.0.0.1:8080/v1"),
            Some(("127.0.0.1".into(), 8080))
        );
        // Defaults come from the scheme, as they do at call time.
        assert_eq!(
            url_host_port("http://example.com/x"),
            Some(("example.com".into(), 80))
        );
        assert_eq!(
            url_host_port("https://example.com/x"),
            Some(("example.com".into(), 443))
        );
        // IPv6 literals KEEP their brackets, because the call path's parser
        // (reqwest) keeps them and the allowlist is matched as host:port on
        // both sides. Stripping them here made an entry that permitted
        // creation fail to permit the call — 027 recurring in miniature, and
        // caught by the test that pins the two parsers together.
        assert_eq!(
            url_host_port("http://[::1]:8080/"),
            Some(("[::1]".into(), 8080))
        );
        assert_eq!(url_host_port("https://[::1]/"), Some(("[::1]".into(), 443)));
        // Userinfo is not the host.
        assert_eq!(
            url_host_port("http://user:pass@example.com:8080/"),
            Some(("example.com".into(), 8080))
        );
        // Not a URL we will call.
        assert_eq!(url_host_port("ftp://example.com"), None);
        assert_eq!(url_host_port("http://"), None);
    }
}

#[test]
fn extension_settings_are_checked_for_version_and_size_only() {
    let config = |version: u32, len: usize| -> wheel_board::NodeConfig {
        serde_json::from_value(serde_json::json!({
            "type": "extension",
            "config": {"extension": "nobody.knows", "kind": "this", "version": version,
                       "settings": {"anything": "x".repeat(len)}}
        }))
        .unwrap()
    };
    assert!(wheel_board::validate_config(&config(1, 8)).is_ok());
    assert!(wheel_board::validate_config(&config(0, 8)).is_err());
    let too_big = config(1, wheel_board::MAX_EXTENSION_SETTINGS_BYTES);
    assert!(wheel_board::validate_config(&too_big).is_err());
}

fn agent_with_workspaces(paths: &[&str]) -> NodeConfig {
    let workspaces: Vec<_> = paths
        .iter()
        .map(|p| serde_json::json!({"path": p}))
        .collect();
    serde_json::from_value(serde_json::json!({
        "type": "agent",
        "harness": "claude",
        "system_prompt": "",
        "run_on_startup": false,
        "ephemeral_context": false,
        "workspaces": workspaces,
    }))
    .unwrap()
}

#[test]
fn duplicate_workspace_paths_are_refused_after_normalisation() {
    for paths in [["a", "a"], ["a", "./a"], ["a/", "a"], ["a//b", "./a/b/"]] {
        let expected = normalize_chest_key(paths[0]).unwrap();
        assert_eq!(
            validate_config(&agent_with_workspaces(&paths)),
            Err(ConfigError::DuplicateWorkspacePath(expected)),
            "{paths:?}"
        );
    }
    assert_eq!(
        validate_config(&agent_with_workspaces(&["a", "b", "a/b", "A"])),
        Ok(())
    );
}

#[test]
fn hidden_characters_in_a_workspace_are_refused_by_field_and_code_point() {
    let agent = |path: &str, url: &str, vault_ref: &str| -> NodeConfig {
        serde_json::from_value(serde_json::json!({
            "type": "agent",
            "harness": "claude",
            "system_prompt": "",
            "run_on_startup": false,
            "ephemeral_context": false,
            "workspaces": [{"path": path, "git": {"url": url, "vault_ref": vault_ref}}],
        }))
        .unwrap()
    };
    let (path, url, vault_ref) = ("repo", "https://example.com/org/repo.git", "git/TOKEN");
    assert_eq!(validate_config(&agent(path, url, vault_ref)), Ok(()));

    // C0, C1, bidi control, zero-width.
    for c in ['\u{0007}', '\u{0085}', '\u{202E}', '\u{200B}'] {
        let tainted = |value: &str| format!("{value}{c}x");
        for (field, cfg) in [
            ("path", agent(&tainted(path), url, vault_ref)),
            ("url", agent(path, &tainted(url), vault_ref)),
            ("vault_ref", agent(path, url, &tainted(vault_ref))),
        ] {
            assert_eq!(
                validate_config(&cfg),
                Err(ConfigError::ForbiddenWorkspaceCharacter {
                    field,
                    code_point: c.into(),
                }),
                "{field} {c:?}"
            );
        }
    }

    for c in "\0\u{001F}\u{007F}\u{009F}\u{061C}\u{200D}\u{200E}\u{200F}\u{202A}\u{2060}\u{2066}\u{2069}\u{FEFF}"
        .chars()
    {
        assert!(
            validate_config(&agent(&format!("a{c}"), url, vault_ref)).is_err(),
            "{c:?}"
        );
    }
}

#[test]
fn a_hidden_character_in_a_git_ref_is_refused() {
    let agent = |git_ref: &str| -> NodeConfig {
        serde_json::from_value(serde_json::json!({
            "type": "agent",
            "harness": "claude",
            "system_prompt": "",
            "run_on_startup": false,
            "ephemeral_context": false,
            "workspaces": [{
                "path": "repo",
                "git": {"url": "https://example.com/org/repo.git", "ref": git_ref},
            }],
        }))
        .unwrap()
    };
    assert_eq!(validate_config(&agent("release/v1.2")), Ok(()));
    for c in ['\u{0007}', '\u{0085}', '\u{202E}', '\u{200B}'] {
        assert_eq!(
            validate_config(&agent(&format!("main{c}"))),
            Err(ConfigError::ForbiddenWorkspaceCharacter {
                field: "ref",
                code_point: c.into(),
            }),
            "{c:?}"
        );
    }
}

fn agent_with_git(path: &str, url: &str, git_ref: &str, vault_ref: &str) -> NodeConfig {
    serde_json::from_value(serde_json::json!({
        "type": "agent",
        "harness": "claude",
        "system_prompt": "",
        "run_on_startup": false,
        "ephemeral_context": false,
        "workspaces": [{
            "path": path,
            "git": {"url": url, "ref": git_ref, "vault_ref": vault_ref},
        }],
    }))
    .unwrap()
}

const URL: &str = "https://example.com/org/repo.git";

#[test]
fn filler_and_format_characters_are_refused_in_a_path_and_a_ref() {
    for c in [
        '\u{00AD}',
        '\u{034F}',
        '\u{115F}',
        '\u{1160}',
        '\u{3164}',
        '\u{FFA0}',
        '\u{17B4}',
        '\u{17B5}',
        '\u{180E}',
        '\u{2028}',
        '\u{2029}',
        '\u{2061}',
        '\u{2064}',
        '\u{206A}',
        '\u{206F}',
        '\u{FFF9}',
        '\u{FFFB}',
        '\u{E0000}',
        '\u{E007F}',
    ] {
        let tainted = format!("a{c}");
        for (field, cfg) in [
            ("path", agent_with_git(&tainted, URL, "main", "git/TOKEN")),
            ("ref", agent_with_git("repo", URL, &tainted, "git/TOKEN")),
        ] {
            assert_eq!(
                validate_config(&cfg),
                Err(ConfigError::ForbiddenWorkspaceCharacter {
                    field,
                    code_point: c.into(),
                }),
                "{field} {c:?}"
            );
        }
    }
}

#[test]
fn a_workspace_url_and_vault_ref_are_printable_ascii() {
    assert_eq!(
        validate_config(&agent_with_git("caf\u{e9}", URL, "caf\u{e9}", "git/TOKEN")),
        Ok(())
    );
    for (value, code_point) in [("\u{e9}", 0xE9), (" ", 0x20), ("\u{0430}", 0x0430)] {
        for (field, cfg) in [
            (
                "url",
                agent_with_git("repo", &format!("{URL}{value}"), "main", "git/TOKEN"),
            ),
            (
                "vault_ref",
                agent_with_git("repo", URL, "main", &format!("git/TOKEN{value}")),
            ),
        ] {
            assert_eq!(
                validate_config(&cfg),
                Err(ConfigError::ForbiddenWorkspaceCharacter { field, code_point }),
                "{field} {value:?}"
            );
        }
    }
}

#[test]
fn a_workspace_may_not_go_through_a_git_directory() {
    for path in [".git", "a/.git", "x/.GIT/hooks", "./.Git/"] {
        let expected = normalize_chest_key(path).unwrap();
        assert_eq!(
            validate_config(&agent_with_workspaces(&[path])),
            Err(ConfigError::GitDirWorkspacePath(expected)),
            "{path:?}"
        );
    }
    assert_eq!(
        validate_config(&agent_with_workspaces(&[".github", "repo.git", "a/git"])),
        Ok(())
    );
}

#[test]
fn stored_workspaces_can_be_checked_on_their_own() {
    let workspaces = |paths: &[&str]| -> Vec<Workspace> {
        paths
            .iter()
            .map(|p| Workspace {
                path: (*p).into(),
                git: None,
            })
            .collect()
    };
    assert_eq!(validate_workspaces(&[]), Ok(()));
    assert_eq!(validate_workspaces(&workspaces(&["a", "b"])), Ok(()));
    assert_eq!(
        validate_workspaces(&workspaces(&["a", "./a"])),
        Err(ConfigError::DuplicateWorkspacePath("a".into()))
    );
    assert_eq!(
        validate_workspaces(&workspaces(&["b", "a/.git"])),
        Err(ConfigError::GitDirWorkspacePath("a/.git".into()))
    );
}
