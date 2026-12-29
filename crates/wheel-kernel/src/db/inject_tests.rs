//! docs/plans/vault-secrets-stay-local.md §6, at kernel level.

use super::*;
use crate::vault::{self, PutRefusal, VaultKey};
use wheel_board::{
    AgentConfig, McpConfig, ScriptConfig, ScriptLanguage, ToolConfig, VaultConfig, WireError,
};

fn vk() -> VaultKey {
    VaultKey::from_base64("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap()
}

fn mem() -> Connection {
    crate::db::open_memory().unwrap()
}

fn add(conn: &Connection, name: &str, config: NodeConfig) -> Uuid {
    let node = Node::new(
        Uuid::new_v4(),
        name.parse().unwrap(),
        Position::default(),
        config,
    );
    create(conn, &node).unwrap();
    node.id
}

fn agent(conn: &Connection, name: &str) -> Uuid {
    add(conn, name, NodeConfig::Agent(AgentConfig::default()))
}

fn script(conn: &Connection, name: &str) -> Uuid {
    let config = ScriptConfig {
        language: ScriptLanguage::Python,
        source: "print(1)".into(),
        timeout_secs: None,
    };
    add(conn, name, NodeConfig::Script(config))
}

fn mcp(conn: &Connection, name: &str) -> Uuid {
    let config = McpConfig::Stdio {
        command: "server".into(),
        args: None,
        env: None,
    };
    add(conn, name, NodeConfig::Mcp(config))
}

fn tool(conn: &Connection, name: &str, refs: &[&str]) -> Uuid {
    add(conn, name, NodeConfig::Tool(tool_config(refs)))
}

fn tool_config(refs: &[&str]) -> ToolConfig {
    let params: Vec<serde_json::Value> = refs
        .iter()
        .enumerate()
        .map(|(i, r)| {
            serde_json::json!({
                "name": format!("p{i}"),
                "location": "header",
                "fill": { "mode": "vault", "vault_ref": r },
            })
        })
        .collect();
    serde_json::from_value(serde_json::json!({
        "kind": "http",
        "source": { "format": "manual", "raw": "", "imported_at": "2026-01-01T00:00:00Z" },
        "base_url": "https://example.com",
        "operations": [{ "id": "go", "method": "GET", "path": "/", "params": params }],
    }))
    .unwrap()
}

fn vault_with(conn: &Connection, name: &str, keys: &[&str]) -> Uuid {
    let id = add(
        conn,
        name,
        NodeConfig::Vault(VaultConfig {
            keys: keys.iter().map(|k| k.to_string()).collect(),
        }),
    );
    for k in keys {
        vault::put(conn, &vk(), id, k, &format!("value-of-{k}")).unwrap();
    }
    id
}

/// A vault row written before names were reserved, under a `read` wire.
fn legacy_key(conn: &Connection, vault: Uuid, key: &str) {
    conn.execute(
        "INSERT INTO vault_values (node_id, key, ciphertext, nonce, updated_at)
         VALUES (?1, ?2, x'00', x'000000000000000000000000', '')",
        params![vault.to_string(), key],
    )
    .unwrap();
}

fn pick(keys: &[(&str, Option<&str>)]) -> Vec<InjectKey> {
    keys.iter()
        .map(|(key, env)| InjectKey {
            key: key.to_string(),
            env: env.map(str::to_string),
        })
        .collect()
}

fn inject(
    conn: &Connection,
    from: Uuid,
    vault: Uuid,
    keys: &[(&str, Option<&str>)],
) -> Result<Option<String>, BoardError> {
    let keys = pick(keys);
    match wire_mode(conn, from, vault, WireType::Read)? {
        None => create_wire(conn, from, vault, WireType::Read, Some(keys)),
        Some(_) => set_wire_inject(conn, from, vault, WireType::Read, Some(Some(keys))),
    }
}

fn read(conn: &Connection, from: Uuid, vault: Uuid) -> Result<Option<String>, BoardError> {
    add_wire(conn, from, vault, WireType::Read, None)
}

fn mode(conn: &Connection, from: Uuid, vault: Uuid) -> Option<Option<Vec<InjectKey>>> {
    wire_mode(conn, from, vault, WireType::Read).unwrap()
}

fn env(conn: &Connection, node: Uuid) -> Vec<(String, String)> {
    let mut env = vault::env_for_spawn(conn, &vk(), node, None, false).unwrap();
    env.sort();
    env
}

fn names(conn: &Connection, node: Uuid) -> Vec<String> {
    env(conn, node).into_iter().map(|(k, _)| k).collect()
}

fn pairs(want: &[(&str, &str)]) -> Vec<(String, String)> {
    want.iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn why<T: std::fmt::Debug>(r: Result<T, BoardError>) -> String {
    match r {
        Err(BoardError::Wire(WireError::Inject(m))) => m,
        Err(BoardError::Ambiguous(m)) => m,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// §6 1 and 7: exactly the selected keys, under the chosen names, for an agent
/// and a script; a read wire is as before.
#[test]
fn an_inject_wire_delivers_exactly_the_selection() {
    let c = mem();
    let secrets = vault_with(&c, "secrets", &["DB", "STRIPE", "UNSELECTED"]);
    for node in [agent(&c, "a"), script(&c, "s"), mcp(&c, "m")] {
        inject(
            &c,
            node,
            secrets,
            &[("DB", None), ("STRIPE", Some("PAY")), ("ABSENT", None)],
        )
        .unwrap();
        assert_eq!(
            env(&c, node),
            pairs(&[("DB", "value-of-DB"), ("PAY", "value-of-STRIPE")])
        );
    }
    let reader = agent(&c, "reader");
    read(&c, reader, secrets).unwrap();
    assert_eq!(names(&c, reader), ["DB", "STRIPE", "UNSELECTED"]);
    let none = agent(&c, "none");
    inject(&c, none, secrets, &[]).unwrap();
    assert!(env(&c, none).is_empty(), "an empty list injects nothing");
}

/// §6 2 and 6a: what `secret get` and `secret list` may do.
#[test]
fn secret_get_is_refused_over_inject_and_list_shows_the_selection() {
    let c = mem();
    let secrets = vault_with(&c, "secrets", &["DB", "STRIPE"]);
    let (a, b, stranger) = (agent(&c, "a"), script(&c, "b"), agent(&c, "c"));
    inject(&c, a, secrets, &[("DB", None), ("ABSENT", None)]).unwrap();
    read(&c, b, secrets).unwrap();

    let refusal = vault::check_secret_get(&c, a, secrets).unwrap_err();
    assert_eq!(
        refusal,
        "vault secrets is wired as inject: its values are given only as environment variables"
    );
    vault::check_secret_get(&c, b, secrets).unwrap();
    assert!(vault::check_secret_get(&c, stranger, secrets).is_err());
    assert_eq!(vault::listable_keys(&c, a, secrets).unwrap(), ["DB"]);
    assert_eq!(
        vault::listable_keys(&c, b, secrets).unwrap(),
        ["DB", "STRIPE"]
    );
    assert!(vault::listable_keys(&c, stranger, secrets)
        .unwrap()
        .is_empty());
}

/// §6 3 and 6a: where inject may go and which names it may use.
#[test]
fn validation_refuses_the_wrong_wire_and_the_wrong_name() {
    let c = mem();
    let secrets = vault_with(&c, "secrets", &["DB"]);
    let notes = add(
        &c,
        "notes",
        NodeConfig::Ctx(wheel_board::CtxConfig {
            markdown: String::new(),
        }),
    );
    let a = agent(&c, "a");
    let off = create_wire(&c, a, notes, WireType::Read, Some(Vec::new()));
    assert!(why(off).contains("vault"));

    for name in [
        "PATH",
        "WHEEL_X",
        "LD_PRELOAD",
        "GIT_ASKPASS",
        "HTTPS_PROXY",
        "ANTHROPIC_BASE_URL",
        "NODE_EXTRA_CA_CERTS",
        "SSL_CERT_FILE",
        "CLAUDE_CONFIG_DIR",
    ] {
        assert!(
            why(inject(&c, a, secrets, &[("DB", Some(name))])).contains("reserved"),
            "{name}"
        );
        // Without a chosen name, the key is the name.
        assert!(why(inject(&c, a, secrets, &[(name, None)])).contains("reserved"));
    }
    for name in ["lower", "1A", "A-B", ""] {
        assert!(why(inject(&c, a, secrets, &[("DB", Some(name))])).contains("variable name"));
    }
    let twice = inject(&c, a, secrets, &[("DB", Some("X")), ("OTHER", Some("X"))]);
    assert!(why(twice).contains("twice"));
    assert_eq!(mode(&c, a, secrets), None, "a refusal writes nothing");
}

/// §6 3 and 3b: one variable, one source, across modes.
#[test]
fn two_sources_for_one_variable_are_refused_at_the_wire_and_the_put() {
    let c = mem();
    let one = vault_with(&c, "one", &["DB"]);
    let two = vault_with(&c, "two", &["OTHER"]);
    let a = agent(&c, "a");
    read(&c, a, one).unwrap();

    let clash = why(inject(&c, a, two, &[("OTHER", Some("DB"))]));
    assert!(clash.contains("one") && clash.contains("two"), "{clash}");
    inject(&c, a, two, &[("OTHER", None), ("LATER", Some("LATE"))]).unwrap();

    // A key added to the read vault that the inject wire already claims.
    let put = vault::check_put(&c, one, "LATE").unwrap();
    assert!(matches!(put, Err(PutRefusal::Collision(_))), "{put:?}");
    assert_eq!(
        vault::supplies_key(&c, a, "LATE", one).unwrap().as_deref(),
        Some("two")
    );
    vault::check_put(&c, one, "FINE").unwrap().unwrap();
    // A key added to an inject vault reaches nobody unselected.
    vault::check_put(&c, two, "DB").unwrap().unwrap();

    // Scripts are held to it too.
    let s = script(&c, "s");
    read(&c, s, one).unwrap();
    why(inject(&c, s, two, &[("OTHER", Some("DB"))]));

    // The backstop: a collision that reached storage anyway refuses the start.
    vault::put(&c, &vk(), two, "DB", "x").unwrap();
    c.execute(
        "UPDATE wires SET inject = NULL WHERE to_id = ?1",
        [two.to_string()],
    )
    .unwrap();
    let start = vault::env_for_spawn(&c, &vk(), a, None, false).unwrap_err();
    assert!(start.to_string().contains("DB"), "{start}");
}

/// §6 3b and 6a: reserved names at PUT, on a read wire, and at spawn.
#[test]
fn a_reserved_name_is_refused_on_the_way_in_and_skipped_if_already_there() {
    let c = mem();
    let secrets = vault_with(&c, "secrets", &["DB"]);
    let a = agent(&c, "a");
    read(&c, a, secrets).unwrap();
    let put = vault::check_put(&c, secrets, "HTTPS_PROXY").unwrap();
    assert!(matches!(put, Err(PutRefusal::Reserved { .. })), "{put:?}");
    assert!(vault::put(&c, &vk(), secrets, "PATH", "x").is_err());

    legacy_key(&c, secrets, "http_proxy");
    let got = vault::spawn_env(&c, &vk(), a, None, false).unwrap();
    assert_eq!(got.vars, pairs(&[("DB", "value-of-DB")]));
    assert_eq!(got.skipped.len(), 1);
    assert_eq!(got.skipped[0].key, "http_proxy");
    // An existing wire can be re-stated; a new one cannot be drawn.
    read(&c, a, secrets).unwrap();
    assert!(why(read(&c, agent(&c, "b"), secrets)).contains("http_proxy"));
    inject(&c, agent(&c, "d"), secrets, &[("DB", None)]).unwrap();
}

/// A reserved key name is only a problem where it would be exported as is.
#[test]
fn a_reserved_key_is_storable_until_something_reads_the_whole_vault() {
    let c = mem();
    let v = vault_with(&c, "v", &["DB"]);
    let (a, s, t) = (agent(&c, "a"), script(&c, "s"), tool(&c, "t", &[]));
    read(&c, t, v).unwrap();
    inject(&c, a, v, &[("DB", None)]).unwrap();

    for key in ["SSH_PRIVATE_KEY", "GIT_TOKEN", "NODE_AUTH_TOKEN"] {
        assert!(vault::check_put(&c, v, key).unwrap().is_ok(), "{key}");
        vault::put(&c, &vk(), v, key, "stored").unwrap();
    }
    assert!(why(inject(&c, a, v, &[("GIT_TOKEN", None)])).contains("GIT_TOKEN"));
    inject(&c, a, v, &[("GIT_TOKEN", Some("FORGE_TOKEN"))]).unwrap();
    assert_eq!(env(&c, a), pairs(&[("FORGE_TOKEN", "stored")]));
    assert!(read(&c, s, v).is_err());
    assert!(set_wire_inject(&c, a, v, WireType::Read, Some(None)).is_err());
}

/// D1: what a rollback would widen, by name, with no values.
#[test]
fn inject_wires_are_listed_by_name_and_read_wires_are_not() {
    let c = mem();
    let v = vault_with(&c, "v", &["DB", "STRIPE"]);
    let (a, b) = (agent(&c, "a"), agent(&c, "b"));
    read(&c, b, v).unwrap();
    assert_eq!(inject_wires(&c).unwrap(), []);
    inject(&c, a, v, &[("STRIPE", None), ("DB", Some("URL"))]).unwrap();

    let listed = |names: &[&str]| InjectWire {
        from: "a".into(),
        vault: "v".into(),
        names: names.iter().map(|n| n.to_string()).collect(),
    };
    assert_eq!(inject_wires(&c).unwrap(), [listed(&["STRIPE", "URL"])]);

    c.execute(
        "UPDATE wires SET inject = 'junk' WHERE inject IS NOT NULL",
        [],
    )
    .unwrap();
    assert_eq!(inject_wires(&c).unwrap(), [listed(&[])]);

    c.execute_batch("ALTER TABLE wires DROP COLUMN inject")
        .unwrap();
    assert_eq!(inject_wires(&c).unwrap(), []);
}

/// §6 4 and 4b: authentication is what arrives, not what is in the vault.
#[test]
fn auth_is_detected_by_the_variable_that_arrives() {
    let c = mem();
    let claude = wheel_board::Harness::Claude;
    let secrets = vault_with(&c, "secrets", &["TOKEN"]);
    let a = agent(&c, "a");
    let detail = |c: &Connection, a| vault::credential_detail(c, a, claude).unwrap();

    inject(
        &c,
        a,
        secrets,
        &[("TOKEN", Some("CLAUDE_CODE_OAUTH_TOKEN"))],
    )
    .unwrap();
    assert_eq!(detail(&c, a).unwrap().1, "TOKEN");

    let other = vault_with(&c, "other", &["CLAUDE_CODE_OAUTH_TOKEN"]);
    assert!(why(read(&c, a, other)).contains("CLAUDE_CODE_OAUTH_TOKEN"));

    inject(&c, a, secrets, &[("TOKEN", None)]).unwrap();
    assert_eq!(detail(&c, a), None, "a credential key under another name");
    inject(&c, a, secrets, &[("ANTHROPIC_API_KEY", None)]).unwrap();
    assert_eq!(detail(&c, a), None, "selected but not in the vault");
}

/// §6 4b: a fallback over inject supplies only its selection.
#[test]
fn a_fallback_over_inject_supplies_only_the_selected_keys() {
    let c = mem();
    let main = vault_with(&c, "main", &["ANTHROPIC_API_KEY"]);
    let standby = vault_with(&c, "standby", &["SPARE", "CODEX_API_KEY"]);
    let a = agent(&c, "a");
    inject(&c, a, main, &[("ANTHROPIC_API_KEY", None)]).unwrap();
    inject(
        &c,
        a,
        standby,
        &[("SPARE", Some("CLAUDE_CODE_OAUTH_TOKEN"))],
    )
    .unwrap();

    let spawn = |fallback| vault::env_for_spawn(&c, &vk(), a, Some(standby), fallback).unwrap();
    assert_eq!(
        spawn(false),
        pairs(&[("ANTHROPIC_API_KEY", "value-of-ANTHROPIC_API_KEY")])
    );
    assert_eq!(
        spawn(true),
        pairs(&[("CLAUDE_CODE_OAUTH_TOKEN", "value-of-SPARE")])
    );
}

/// §6 6c: the access token and nothing else, whatever the name.
#[test]
fn a_stored_login_yields_only_its_access_token_under_any_name() {
    let c = mem();
    let secrets = vault_with(&c, "logins", &[]);
    let session = crate::auth::OauthSession::for_tests(
        "sk-ant-oat01-access",
        "sk-ant-ort01-refresh",
        4_102_444_800_000,
        &["user:inference"],
        None,
    );
    let key = wheel_board::CLAUDE_OAUTH_SESSION;
    vault::put(&c, &vk(), secrets, key, &session.to_vault_value()).unwrap();
    for (i, env_name) in [None, Some("ANYTHING_ELSE")].into_iter().enumerate() {
        let a = agent(&c, &format!("a{i}"));
        inject(&c, a, secrets, &[(key, env_name)]).unwrap();
        let want = env_name.unwrap_or("CLAUDE_CODE_OAUTH_TOKEN");
        assert_eq!(env(&c, a), pairs(&[(want, "sk-ant-oat01-access")]));
        let is_credential = vault::session_vault_for(&c, a).unwrap().is_some();
        assert_eq!(is_credential, env_name.is_none());
    }
}

/// §6 5: wires from before the column are read wires, and the field survives
/// serialising a node, which is what export carries.
#[test]
fn migrated_wires_are_read_and_the_mode_round_trips() {
    let dir = std::env::temp_dir().join(format!("wheel-inject-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("wheel.db");
    let (a, v);
    {
        let c = crate::db::open(&path).unwrap();
        a = agent(&c, "a");
        v = vault_with(&c, "v", &["DB"]);
        read(&c, a, v).unwrap();
        c.execute_batch("ALTER TABLE wires DROP COLUMN inject")
            .unwrap();
    }
    let c = crate::db::open(&path).unwrap();
    assert_eq!(mode(&c, a, v), Some(None));
    assert_eq!(names(&c, a), ["DB"]);

    inject(&c, a, v, &[("DB", Some("URL"))]).unwrap();
    let node = get(&c, a).unwrap().unwrap();
    let back: Node = serde_json::from_value(serde_json::to_value(&node).unwrap()).unwrap();
    assert_eq!(back.wires[0].inject, Some(pick(&[("DB", Some("URL"))])));

    // An unreadable stored mode selects nothing.
    c.execute("UPDATE wires SET inject = 'junk'", []).unwrap();
    assert!(env(&c, a).is_empty());
    drop(c);
    std::fs::remove_dir_all(&dir).ok();
}

/// §6 6b: leaving the field out never widens.
#[test]
fn omission_keeps_the_mode_and_only_null_reads() {
    let c = mem();
    let v = vault_with(&c, "v", &["DB"]);
    let a = agent(&c, "a");
    inject(&c, a, v, &[("DB", None)]).unwrap();
    let selected = Some(Some(pick(&[("DB", None)])));

    set_wire_inject(&c, a, v, WireType::Read, None).unwrap();
    create_wire(&c, a, v, WireType::Read, None).unwrap();
    add_wire(&c, a, v, WireType::Read, None).unwrap();
    assert_eq!(mode(&c, a, v), selected);
    set_wire_inject(&c, a, v, WireType::Read, Some(None)).unwrap();
    assert_eq!(mode(&c, a, v), Some(None));

    let parse = |body: &str| -> InjectChange {
        let spec = format!(r#"{{"from":"{a}","to":"{v}","type":"read"{body}}}"#);
        serde_json::from_str::<wheel_board::WireSpec>(&spec)
            .unwrap()
            .inject
    };
    assert_eq!(parse(""), None);
    assert_eq!(parse(r#","inject":null"#), Some(None));
    assert_eq!(parse(r#","inject":[]"#), Some(Some(Vec::new())));
}

/// §6 6b on the create path: a create without a selection never resets an inject wire.
#[test]
fn creating_an_existing_wire_without_inject_keeps_its_mode() {
    let c = mem();
    let v = vault_with(&c, "v", &["DB"]);
    let a = agent(&c, "a");
    let selected = Some(pick(&[("DB", None)]));
    create_wire(&c, a, v, WireType::Read, selected.clone()).unwrap();

    let again = create_wire(&c, a, v, WireType::Read, None);
    assert!(
        matches!(again, Ok(_) | Err(BoardError::WireExists)),
        "{again:?}"
    );
    assert_eq!(mode(&c, a, v), Some(selected));
}

/// §6 6: a grant is never wider than what the grantor holds.
#[test]
fn a_grant_is_a_subset_under_the_grantors_names() {
    let c = mem();
    let v = vault_with(&c, "v", &["DB", "STRIPE", "OTHER"]);
    let (boss, all, some, reader) = (
        agent(&c, "boss"),
        agent(&c, "all"),
        agent(&c, "some"),
        agent(&c, "reader"),
    );
    let held = [("DB", Some("URL")), ("STRIPE", None)];
    inject(&c, boss, v, &held).unwrap();

    // `add_wire` with a grantor cannot make the read wire it would otherwise.
    add_wire(&c, all, v, WireType::Read, Some(boss)).unwrap();
    assert_eq!(mode(&c, all, v), Some(Some(pick(&held))));
    let asked = ["DB".to_string()];
    grant_vault_wire(&c, boss, some, v, Some(&asked)).unwrap();
    assert_eq!(mode(&c, some, v), Some(Some(pick(&held[..1]))));
    let over = grant_vault_wire(&c, boss, reader, v, Some(&["OTHER".to_string()]));
    assert!(why(over).contains("OTHER"));
    let stranger = agent(&c, "stranger");
    why(grant_vault_wire(&c, stranger, reader, v, None));
    assert_eq!(mode(&c, reader, v), None);

    // An existing wire is left alone, neither widened nor narrowed.
    let own = agent(&c, "own");
    read(&c, own, v).unwrap();
    add_wire(&c, own, v, WireType::Read, Some(boss)).unwrap();
    assert_eq!(mode(&c, own, v), Some(None));

    // From a read wire: read, or a selection.
    let free = agent(&c, "free");
    grant_vault_wire(&c, own, free, v, None).unwrap();
    assert_eq!(mode(&c, free, v), Some(None));
}

/// §6 6d: narrowing a grantor's wire carries down the chain.
#[test]
fn narrowing_and_removal_cascade_to_granted_wires() {
    let c = mem();
    let v = vault_with(&c, "v", &["DB", "STRIPE"]);
    let (boss, mid, leaf) = (agent(&c, "boss"), agent(&c, "mid"), agent(&c, "leaf"));
    let setup = || {
        create_wire(&c, boss, v, WireType::Read, None).unwrap();
        set_wire_inject(&c, boss, v, WireType::Read, Some(None)).unwrap();
        grant_vault_wire(&c, boss, mid, v, None).unwrap();
        grant_vault_wire(&c, mid, leaf, v, None).unwrap();
    };

    setup();
    inject(&c, boss, v, &[("DB", None)]).unwrap();
    for node in [mid, leaf] {
        assert_eq!(mode(&c, node, v), Some(Some(pick(&[("DB", None)]))));
    }
    // Nothing left in common: removed, all the way down.
    inject(&c, boss, v, &[("STRIPE", None)]).unwrap();
    assert_eq!((mode(&c, mid, v), mode(&c, leaf, v)), (None, None));

    setup();
    remove_wire(&c, boss, v, WireType::Read).unwrap();
    assert_eq!((mode(&c, mid, v), mode(&c, leaf, v)), (None, None));

    read(&c, boss, v).unwrap();
    setup();
    delete(&c, boss).unwrap();
    assert_eq!((mode(&c, mid, v), mode(&c, leaf, v)), (None, None));
}

/// §6 7a and 7a2: a tool's fills, at save and at each use.
#[test]
fn a_tool_fill_must_name_a_selected_key() {
    let c = mem();
    let v = vault_with(&c, "v", &["DB", "STRIPE"]);
    let t = tool(&c, "t", &[]);
    let named = why(inject(&c, t, v, &[("DB", Some("URL"))]));
    assert!(named.contains("env name"), "{named}");
    inject(&c, t, v, &[("DB", None)]).unwrap();

    let mut node = get(&c, t).unwrap().unwrap();
    node.config = NodeConfig::Tool(tool_config(&["v/STRIPE"]));
    assert!(why(update(&c, &node)).contains("STRIPE"));
    node.config = NodeConfig::Tool(tool_config(&["v/DB"]));
    update(&c, &node).unwrap();

    vault::check_key_selected(&c, t, v, "DB").unwrap();
    inject(&c, t, v, &[("STRIPE", None)]).unwrap();
    let dropped = vault::check_key_selected(&c, t, v, "DB").unwrap_err();
    assert!(dropped.contains("DB"), "{dropped}");
    // The saved fill does not hold the node's other edits hostage.
    let mut moved = get(&c, t).unwrap().unwrap();
    moved.position = Position::default();
    update(&c, &moved).unwrap();

    set_wire_inject(&c, t, v, WireType::Read, Some(None)).unwrap();
    vault::check_key_selected(&c, t, v, "DB").unwrap();
    remove_wire(&c, t, v, WireType::Read).unwrap();
    assert!(vault::check_key_selected(&c, t, v, "DB").is_err());
}

/// §6 7b: an mcp node takes a vault by selection only.
#[test]
fn an_mcp_vault_wire_is_inject_only() {
    let c = mem();
    let v = vault_with(&c, "v", &["DB"]);
    let m = mcp(&c, "m");
    assert!(why(read(&c, m, v)).contains("inject"));
    assert_eq!(mode(&c, m, v), None);
    inject(&c, m, v, &[("DB", None)]).unwrap();
    assert!(why(set_wire_inject(&c, m, v, WireType::Read, Some(None))).contains("inject"));
    read(&c, m, v).unwrap();
    assert_eq!(names(&c, m), ["DB"]);
}

/// Plan §4: a create never changes a mode, and a change never creates.
#[test]
fn create_and_change_are_separate() {
    let c = mem();
    let v = vault_with(&c, "v", &["DB"]);
    let a = agent(&c, "a");
    let selection = || Some(pick(&[("DB", None)]));
    let change = |to| set_wire_inject(&c, a, v, WireType::Read, to);

    for to in [None, Some(None), Some(selection())] {
        assert!(matches!(change(to), Err(BoardError::WireNotFound)));
    }
    assert_eq!(mode(&c, a, v), None);

    create_wire(&c, a, v, WireType::Read, None).unwrap();
    let again = create_wire(&c, a, v, WireType::Read, selection());
    assert!(matches!(again, Err(BoardError::WireExists)), "{again:?}");
    assert_eq!(mode(&c, a, v), Some(None));

    change(Some(selection())).unwrap();
    change(None).unwrap();
    create_wire(&c, a, v, WireType::Read, None).unwrap();
    assert_eq!(mode(&c, a, v), Some(selection()));
}

/// A change whose cascade cannot be written changes nothing.
#[test]
fn a_change_and_its_cascade_land_together_or_not_at_all() {
    let c = mem();
    let v = vault_with(&c, "v", &["DB"]);
    let (boss, mid) = (agent(&c, "boss"), agent(&c, "mid"));
    create_wire(&c, boss, v, WireType::Read, None).unwrap();
    grant_vault_wire(&c, boss, mid, v, None).unwrap();
    c.execute_batch(&format!(
        "CREATE TRIGGER stuck BEFORE UPDATE ON wires WHEN OLD.from_id = '{mid}'
         BEGIN SELECT RAISE(ABORT, 'stuck'); END"
    ))
    .unwrap();

    let narrowed = inject(&c, boss, v, &[("DB", None)]);
    assert!(narrowed.is_err());
    assert_eq!(mode(&c, boss, v), Some(None));
    assert_eq!(mode(&c, mid, v), Some(None));
}
