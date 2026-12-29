use super::*;
use std::os::unix::fs::PermissionsExt;
use wheel_board::{AgentConfig, Node, NodeConfig, Position, VaultConfig, WireType};

use crate::db::board;

const HOUR_MS: i64 = 60 * 60 * 1000;

fn key() -> VaultKey {
    VaultKey::from_base64("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap()
}

fn add(conn: &Connection, name: &str, config: NodeConfig) -> Uuid {
    let node = Node::new(
        Uuid::new_v4(),
        name.parse().unwrap(),
        Position::default(),
        config,
    );
    board::create(conn, &node).unwrap();
    node.id
}

fn agent(conn: &Connection, name: &str) -> Uuid {
    add(conn, name, NodeConfig::Agent(AgentConfig::default()))
}

/// A vault wired to `agent`, holding `values`.
fn vault_with(conn: &Connection, agent: Uuid, name: &str, values: &[(&str, &str)]) -> Uuid {
    let id = add(
        conn,
        name,
        NodeConfig::Vault(VaultConfig { keys: Vec::new() }),
    );
    board::add_wire(conn, agent, id, WireType::Read, None).unwrap();
    for (k, v) in values {
        vault::put(conn, &key(), id, k, v).unwrap();
    }
    id
}

fn session(access: &str, expires_in_ms: i64) -> OauthSession {
    OauthSession::for_tests(
        access,
        "sk-ant-ort01-REFRESH",
        now_ms() + expires_in_ms,
        &["user:inference"],
        Some("acct-A"),
    )
}

fn tmp() -> auth::ScratchDir {
    let dir = std::env::temp_dir().join(format!("wheel-provider-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    auth::ScratchDir(dir)
}

fn write(path: &Path, contents: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

fn resolved(conn: &Connection, agent: Uuid, fallback: bool) -> Option<(ProviderKind, String)> {
    provider_credential(conn, &key(), agent, fallback)
        .unwrap()
        .map(|c| (c.kind, c.value.expose().to_string()))
}

#[test]
fn an_agent_with_no_credential_resolves_to_none() {
    let c = crate::db::open_memory().unwrap();
    let a = agent(&c, "a");
    vault_with(&c, a, "other", &[("DATABASE_URL", "postgres://x")]);
    assert_eq!(resolved(&c, a, false), None);
}

#[test]
fn a_vault_beats_the_native_login_and_an_api_key_beats_a_token() {
    let c = crate::db::open_memory().unwrap();
    let a = agent(&c, "a");
    store(&c, &key(), a, &pasted("native-key")).unwrap();
    let native = provider_credential(&c, &key(), a, false).unwrap().unwrap();
    assert_eq!(native.source, ProviderSource::NativeLogin);

    let tokens = vault_with(
        &c,
        a,
        "tokens",
        &[("CLAUDE_CODE_OAUTH_TOKEN", "sk-ant-oat01-v")],
    );
    let got = provider_credential(&c, &key(), a, false).unwrap().unwrap();
    assert_eq!(got.source, ProviderSource::Vault(tokens));
    assert_eq!(got.kind, ProviderKind::OAuthBearer);

    vault_with(&c, a, "zz-keys", &[("ANTHROPIC_API_KEY", "sk-ant-api03-v")]);
    assert_eq!(
        resolved(&c, a, false),
        Some((ProviderKind::ApiKey, "sk-ant-api03-v".into()))
    );
}

#[test]
fn a_vaulted_login_resolves_to_its_access_token() {
    let c = crate::db::open_memory().unwrap();
    let a = agent(&c, "a");
    let stored = session("sk-ant-oat01-access", HOUR_MS).to_vault_value();
    vault_with(
        &c,
        a,
        "login",
        &[(wheel_board::CLAUDE_OAUTH_SESSION, &stored)],
    );
    assert_eq!(
        resolved(&c, a, false),
        Some((ProviderKind::OAuthBearer, "sk-ant-oat01-access".into()))
    );
}

#[test]
fn the_fallback_vault_is_used_only_on_a_fallback_and_then_alone() {
    let c = crate::db::open_memory().unwrap();
    let a = agent(&c, "a");
    store(&c, &key(), a, &pasted("native-key")).unwrap();
    let standby = vault_with(&c, a, "standby", &[("ANTHROPIC_API_KEY", "standby-key")]);
    let mut node = board::get(&c, a).unwrap().unwrap();
    if let NodeConfig::Agent(cfg) = &mut node.config {
        cfg.fallback_vault = Some(standby);
    }
    board::update(&c, &node).unwrap();

    assert_eq!(
        resolved(&c, a, false),
        Some((ProviderKind::ApiKey, "native-key".into()))
    );
    assert_eq!(
        resolved(&c, a, true),
        Some((ProviderKind::ApiKey, "standby-key".into()))
    );
    vault::delete(&c, standby, "ANTHROPIC_API_KEY").unwrap();
    assert_eq!(resolved(&c, a, true), None, "never the native login");
}

#[test]
fn two_vaults_holding_the_same_credential_are_refused() {
    let c = crate::db::open_memory().unwrap();
    let a = agent(&c, "a");
    vault_with(&c, a, "one", &[("ANTHROPIC_API_KEY", "k1")]);
    let two = add(
        &c,
        "two",
        NodeConfig::Vault(VaultConfig { keys: Vec::new() }),
    );
    board::add_wire(&c, a, two, WireType::Read, None).unwrap();
    vault::put(&c, &key(), two, "ANTHROPIC_API_KEY", "k2").unwrap();
    assert!(provider_credential(&c, &key(), a, false).is_err());
}

#[test]
fn a_native_login_round_trips_sealed_and_bound_to_its_node() {
    let c = crate::db::open_memory().unwrap();
    let (a, b) = (agent(&c, "a"), agent(&c, "b"));
    let login = NativeLogin::Session(session("sk-ant-oat01-ACCESS", HOUR_MS));
    store(&c, &key(), a, &login).unwrap();

    let Some(NativeLogin::Session(back)) = load(&c, &key(), a).unwrap() else {
        panic!("not a session")
    };
    assert_eq!(back.refresh_token(), Some("sk-ant-ort01-REFRESH"));
    assert_eq!(back.account().account_uuid.as_deref(), Some("acct-A"));
    let (kind, expires) = native_login_status(&c, a).unwrap().unwrap();
    assert_eq!(kind, ProviderKind::OAuthBearer);
    assert!(expires.is_some());

    let raw: Vec<u8> = c
        .query_row("SELECT ciphertext FROM native_logins", [], |r| r.get(0))
        .unwrap();
    let raw = String::from_utf8_lossy(&raw);
    assert!(!raw.contains("sk-ant-o"), "stored in the clear");

    // A row lifted onto another node does not open there.
    c.execute("UPDATE native_logins SET node_id = ?1", [b.to_string()])
        .unwrap();
    assert!(load(&c, &key(), b).is_err());

    assert!(delete_native_login(&c, b).unwrap());
    assert!(!delete_native_login(&c, b).unwrap());
}

#[test]
fn a_removed_node_takes_its_login_with_it() {
    let c = crate::db::open_memory().unwrap();
    let a = agent(&c, "a");
    store(&c, &key(), a, &pasted("k")).unwrap();
    board::delete(&c, a).unwrap();
    let n: i64 = c
        .query_row("SELECT count(*) FROM native_logins", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 0);
}

fn store_json(access: &str) -> String {
    format!(
        r#"{{"claudeAiOauth":{{"accessToken":"{access}","refreshToken":"sk-ant-ort01-REFRESH","expiresAt":{},"scopes":["user:inference"]}}}}"#,
        now_ms() + HOUR_MS
    )
}

#[test]
fn migration_imports_the_login_deletes_the_files_and_is_idempotent() {
    for layout in [".credentials.json", ".claude/.credentials.json"] {
        let c = crate::db::open_memory().unwrap();
        let a = agent(&c, "a");
        let dir = tmp();
        write(&dir.0.join(layout), &store_json("sk-ant-oat01-mine"));
        write(
            &dir.0.join(".claude.json"),
            r#"{"oauthAccount":{"accountUuid":"acct-9"}}"#,
        );
        let run = || migrate_native_login(&c, &key(), a, &dir.0, Import::IfNone).unwrap();

        assert_eq!(run(), Migration::Imported, "{layout}");
        assert!(!dir.0.join(layout).exists(), "{layout}");
        assert_eq!(run(), Migration::NoFiles);
        assert_eq!(
            resolved(&c, a, false),
            Some((ProviderKind::OAuthBearer, "sk-ant-oat01-mine".into()))
        );
        let Some(NativeLogin::Session(s)) = load(&c, &key(), a).unwrap() else {
            panic!("not a session")
        };
        assert_eq!(s.account().account_uuid.as_deref(), Some("acct-9"));
    }
}

#[test]
fn a_pasted_token_wins_over_the_cli_store_and_both_go() {
    let c = crate::db::open_memory().unwrap();
    let a = agent(&c, "a");
    let dir = tmp();
    write(&dir.0.join("wheel-token"), "sk-ant-api03-pasted\n");
    write(&dir.0.join(".credentials.json"), &store_json("x"));
    migrate_native_login(&c, &key(), a, &dir.0, Import::IfNone).unwrap();

    assert_eq!(
        resolved(&c, a, false),
        Some((ProviderKind::ApiKey, "sk-ant-api03-pasted".into()))
    );
    assert!(!dir.0.join("wheel-token").exists());
    assert!(!dir.0.join(".credentials.json").exists());
}

#[test]
fn a_later_file_replaces_the_login_only_after_a_sign_in() {
    let c = crate::db::open_memory().unwrap();
    let a = agent(&c, "a");
    store(&c, &key(), a, &pasted("operators")).unwrap();
    let dir = tmp();
    let file = dir.0.join(".credentials.json");
    let run = |import| migrate_native_login(&c, &key(), a, &dir.0, import).unwrap();

    write(&file, &store_json("sk-ant-oat01-planted"));
    assert_eq!(run(Import::IfNone), Migration::Discarded);
    assert!(!file.exists());
    assert_eq!(resolved(&c, a, false).unwrap().1, "operators");

    write(&file, &store_json("sk-ant-oat01-signed-in"));
    assert_eq!(run(Import::Replace), Migration::Imported);
    assert_eq!(resolved(&c, a, false).unwrap().1, "sk-ant-oat01-signed-in");
}

#[test]
fn an_unusable_file_is_reported_and_left_where_it_is() {
    let c = crate::db::open_memory().unwrap();
    let a = agent(&c, "a");
    let dir = tmp();
    let file = dir.0.join(".credentials.json");
    for junk in ["not json", "{}", r#"{"claudeAiOauth":{}}"#] {
        write(&file, junk);
        let got = migrate_native_login(&c, &key(), a, &dir.0, Import::IfNone);
        assert!(got.is_err(), "{junk}");
        assert!(file.exists(), "{junk}");
    }
}

#[test]
fn migration_never_reads_or_deletes_through_a_symlink() {
    let c = crate::db::open_memory().unwrap();
    let a = agent(&c, "a");
    let (sibling, mine) = (tmp(), tmp());
    let theirs = sibling.0.join(".credentials.json");
    use std::os::unix::fs::symlink as link;
    write(&theirs, &store_json("sk-ant-oat01-theirs"));
    let run = |dir: &Path| migrate_native_login(&c, &key(), a, dir, Import::IfNone);

    // The file itself, the nested directory, and the config dir as a link.
    link(&theirs, mine.0.join(".credentials.json")).unwrap();
    assert!(run(&mine.0).is_err());
    std::fs::remove_file(mine.0.join(".credentials.json")).unwrap();

    link(&sibling.0, mine.0.join(".claude")).unwrap();
    assert!(run(&mine.0).is_err());
    std::fs::remove_file(mine.0.join(".claude")).unwrap();

    link(&sibling.0, mine.0.join("home")).unwrap();
    assert!(run(&mine.0.join("home")).is_err());

    assert!(theirs.exists());
    assert_eq!(resolved(&c, a, false), None);
}

#[test]
fn a_node_that_never_signed_in_has_nothing_to_migrate() {
    let c = crate::db::open_memory().unwrap();
    let a = agent(&c, "a");
    let dir = tmp();
    for path in [dir.0.clone(), dir.0.join("never-made")] {
        let got = migrate_native_login(&c, &key(), a, &path, Import::IfNone).unwrap();
        assert_eq!(got, Migration::NoFiles);
    }
}

/// A CLI standing in for the token exchange. Each call is counted, and leaves
/// `answer` as the renewed store, or fails saying `answer`.
struct FakeCli {
    dir: auth::ScratchDir,
}

impl FakeCli {
    fn answering(script: &str) -> Self {
        let dir = tmp();
        let path = dir.0.join("claude");
        let count = dir.0.join("calls");
        write(
            &path,
            &format!("#!/bin/sh\necho x >> '{}'\n{script}\n", count.display()),
        );
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
        Self { dir }
    }

    fn renewing_to(access: &str, expires_in_ms: i64) -> Self {
        Self::answering(&format!(
            "cat > \"$CLAUDE_CONFIG_DIR/.credentials.json\" <<'JSON'\n\
             {{\"claudeAiOauth\":{{\"accessToken\":\"{access}\",\"refreshToken\":\"sk-ant-ort01-NEXT\",\
             \"expiresAt\":{},\"scopes\":[\"user:inference\"]}}}}\nJSON",
            now_ms() + expires_in_ms
        ))
    }

    fn refusing() -> Self {
        Self::answering("echo 'Request failed with status code 400' >&2; exit 1")
    }

    fn refresher(&self) -> NativeRefresher {
        NativeRefresher::new(self.dir.0.join("claude").display().to_string())
    }

    fn calls(&self) -> usize {
        std::fs::read_to_string(self.dir.0.join("calls"))
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }
}

fn signed_in(expires_in_ms: i64) -> (Mutex<Connection>, Uuid) {
    let c = crate::db::open_memory().unwrap();
    let a = agent(&c, "a");
    let login = NativeLogin::Session(session("sk-ant-oat01-old", expires_in_ms));
    store(&c, &key(), a, &login).unwrap();
    (Mutex::new(c), a)
}

async fn ask(
    r: &NativeRefresher,
    db: &Mutex<Connection>,
    node: Uuid,
    rejected: Option<&str>,
) -> Result<String, RefreshFailure> {
    let scratch = tmp();
    let rejected = rejected.map(SecretValue::new);
    let got = r
        .credential(db, &key(), node, &scratch.0, rejected.as_ref())
        .await?;
    let left = std::fs::read_dir(&scratch.0).unwrap().count();
    assert_eq!(left, 0, "a renewed login was left on disk");
    Ok(got.unwrap().value.expose().to_string())
}

#[tokio::test]
async fn a_token_is_renewed_on_expiry_and_only_then() {
    let cli = FakeCli::renewing_to("sk-ant-oat01-new", 2 * HOUR_MS);
    let r = cli.refresher();

    let (db, a) = signed_in(HOUR_MS);
    assert_eq!(ask(&r, &db, a, None).await.unwrap(), "sk-ant-oat01-old");
    assert_eq!(cli.calls(), 0);

    let (db, a) = signed_in(-1);
    assert_eq!(ask(&r, &db, a, None).await.unwrap(), "sk-ant-oat01-new");
    assert_eq!(ask(&r, &db, a, None).await.unwrap(), "sk-ant-oat01-new");
    assert_eq!(cli.calls(), 1);
    let Some(NativeLogin::Session(s)) = load(&db.lock().unwrap(), &key(), a).unwrap() else {
        panic!("not a session")
    };
    assert_eq!(s.refresh_token(), Some("sk-ant-ort01-NEXT"));
    assert_eq!(s.account().account_uuid.as_deref(), Some("acct-A"));
}

#[tokio::test]
async fn a_rejected_token_is_renewed_once_however_many_turns_saw_it() {
    let cli = FakeCli::renewing_to("sk-ant-oat01-new", 2 * HOUR_MS);
    let r = cli.refresher();
    let (db, a) = signed_in(HOUR_MS);
    let old = Some("sk-ant-oat01-old");

    let (one, two) = tokio::join!(ask(&r, &db, a, old), ask(&r, &db, a, old));
    assert_eq!(one.unwrap(), "sk-ant-oat01-new");
    assert_eq!(two.unwrap(), "sk-ant-oat01-new");
    assert_eq!(cli.calls(), 1);
}

#[tokio::test]
async fn a_refused_renewal_is_permanent_and_is_not_repeated() {
    let cli = FakeCli::refusing();
    let r = cli.refresher();
    let (db, a) = signed_in(-1);
    for _ in 0..2 {
        let failure = ask(&r, &db, a, None).await.unwrap_err();
        assert!(failure.permanent, "{failure:?}");
        assert!(!format!("{failure:?}").contains("sk-ant-ort01"));
    }
    assert_eq!(cli.calls(), 1);
}

#[tokio::test]
async fn a_failed_renewal_leaves_a_live_token_in_use_unless_it_was_rejected() {
    let cli = FakeCli::refusing();
    let r = cli.refresher();
    // Inside the lead, but not yet lapsed.
    let (db, a) = signed_in(60_000);
    assert_eq!(ask(&r, &db, a, None).await.unwrap(), "sk-ant-oat01-old");
    assert!(ask(&r, &db, a, Some("sk-ant-oat01-old")).await.is_err());
}

#[tokio::test]
async fn a_renewal_that_is_not_newer_is_not_stored() {
    let cli = FakeCli::renewing_to("sk-ant-oat01-new", -HOUR_MS);
    let r = cli.refresher();
    let (db, a) = signed_in(-1);
    assert!(ask(&r, &db, a, None).await.is_err());
    let conn = db.lock().unwrap();
    assert_eq!(resolved(&conn, a, false).unwrap().1, "sk-ant-oat01-old");
}

#[tokio::test]
async fn a_key_cannot_be_renewed_and_a_missing_login_is_none() {
    let cli = FakeCli::refusing();
    let r = cli.refresher();
    let c = crate::db::open_memory().unwrap();
    let (a, b) = (agent(&c, "a"), agent(&c, "b"));
    store(&c, &key(), a, &pasted("sk-ant-api03-k")).unwrap();
    let db = Mutex::new(c);

    assert_eq!(ask(&r, &db, a, None).await.unwrap(), "sk-ant-api03-k");
    let failure = ask(&r, &db, a, Some("sk-ant-api03-k")).await.unwrap_err();
    assert!(failure.permanent);
    let none = r.credential(&db, &key(), b, &tmp().0, None).await.unwrap();
    assert!(none.is_none());
    assert_eq!(cli.calls(), 0);
}

#[test]
fn a_refresh_token_never_reaches_debug_or_display() {
    let c = crate::db::open_memory().unwrap();
    let a = agent(&c, "a");
    let s = session("sk-ant-oat01-ACCESS", HOUR_MS);
    store(&c, &key(), a, &NativeLogin::Session(s.clone())).unwrap();
    let got = provider_credential(&c, &key(), a, false).unwrap().unwrap();

    for said in [
        format!("{s:?}"),
        format!("{s:#?}"),
        format!("{got:?}"),
        format!("{}", got.value),
    ] {
        assert!(!said.contains("sk-ant-o"), "{said}");
    }
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn a_login_goes_out_and_back_in_with_the_proxy_flag() {
    let c = crate::db::open_memory().unwrap();
    let a = agent(&c, "a");
    let dir = tmp();
    let file = dir.0.join(".credentials.json");
    write(&file, &store_json("sk-ant-oat01-mine"));
    write(
        &dir.0.join(".claude.json"),
        r#"{"oauthAccount":{"accountUuid":"acct-9"}}"#,
    );
    let on = || migrate_native_login(&c, &key(), a, &dir.0, Import::IfNone).unwrap();
    let off = || export_native_login(&c, &key(), a, &dir.0).unwrap();

    for _ in 0..2 {
        assert_eq!(on(), Migration::Imported);
        assert_eq!(on(), Migration::NoFiles);
        assert_eq!(off(), Export::Written);
        assert_eq!(mode(&file), 0o600);
        assert!(native_login_status(&c, a).unwrap().is_none());
        assert_eq!(off(), Export::NothingStored);

        let s = auth::read_session(&dir.0).unwrap();
        assert_eq!(s.access_token(), Some("sk-ant-oat01-mine"));
        assert_eq!(s.refresh_token(), Some("sk-ant-ort01-REFRESH"));
        assert_eq!(s.account().account_uuid.as_deref(), Some("acct-9"));
        let written = std::fs::read_to_string(&file).unwrap();
        assert!(!written.contains("oauthAccount"), "the CLI's own shape");
    }
}

#[test]
fn an_export_restores_the_account_and_each_kind_of_login() {
    let c = crate::db::open_memory().unwrap();
    let dir = tmp();
    let fresh = dir.0.join("made-on-export");
    let a = agent(&c, "a");
    let login = NativeLogin::Session(session("sk-ant-oat01-s", HOUR_MS));
    store(&c, &key(), a, &login).unwrap();
    export_native_login(&c, &key(), a, &fresh).unwrap();
    let back = auth::read_session(&fresh).unwrap();
    assert_eq!(back.account().account_uuid.as_deref(), Some("acct-A"));
    assert_eq!(mode(&fresh), 0o700);

    for (name, token) in [("b", "sk-ant-api03-k"), ("c", "sk-ant-oat01-t")] {
        let node = agent(&c, name);
        let dir = tmp();
        store(&c, &key(), node, &pasted(token)).unwrap();
        export_native_login(&c, &key(), node, &dir.0).unwrap();
        assert_eq!(auth::read_token(&dir.0).as_deref(), Some(token));
        assert_eq!(mode(&dir.0.join("wheel-token")), 0o600);
    }
}

#[test]
fn an_export_never_overwrites_a_file_or_follows_a_link() {
    let c = crate::db::open_memory().unwrap();
    let a = agent(&c, "a");
    store(&c, &key(), a, &pasted("sk-ant-api03-k")).unwrap();
    let (dir, sibling) = (tmp(), tmp());
    let theirs = sibling.0.join("theirs");
    write(&theirs, "untouched");
    let export = || export_native_login(&c, &key(), a, &dir.0).unwrap();

    std::os::unix::fs::symlink(&theirs, dir.0.join("wheel-token")).unwrap();
    assert_eq!(export(), Export::FilePresent);
    std::fs::remove_file(dir.0.join("wheel-token")).unwrap();

    // A link waiting at the temporary name is removed, not written through.
    std::os::unix::fs::symlink(&theirs, dir.0.join("wheel-token.wheel-tmp")).unwrap();
    assert_eq!(export(), Export::Written);
    assert_eq!(std::fs::read_to_string(&theirs).unwrap(), "untouched");
}

#[test]
fn a_failed_export_keeps_the_engines_copy() {
    let c = crate::db::open_memory().unwrap();
    let a = agent(&c, "a");
    store(&c, &key(), a, &pasted("sk-ant-api03-k")).unwrap();
    let dir = tmp();
    // A directory in the way of the temporary file cannot be removed.
    std::fs::create_dir(dir.0.join("wheel-token.wheel-tmp")).unwrap();
    assert!(export_native_login(&c, &key(), a, &dir.0).is_err());
    assert!(native_login_status(&c, a).unwrap().is_some());

    // Back on: nothing was written, so the copy still outranks a later file.
    let run = || migrate_native_login(&c, &key(), a, &dir.0, Import::IfNone).unwrap();
    assert_eq!(run(), Migration::NoFiles);
    write(&dir.0.join("wheel-token"), "sk-ant-api03-planted");
    assert_eq!(run(), Migration::Discarded);
    assert_eq!(resolved(&c, a, false).unwrap().1, "sk-ant-api03-k");
}

/// A crash between the write and the delete leaves both. The CLI then rotates
/// the file's token, so the file is the one that counts.
#[test]
fn an_interrupted_export_leaves_the_file_in_charge() {
    for proxy_back_on_first in [true, false] {
        let c = crate::db::open_memory().unwrap();
        let a = agent(&c, "a");
        store(&c, &key(), a, &pasted("sk-ant-api03-old")).unwrap();
        set_handed_back(&c, a, true).unwrap();
        let dir = tmp();
        write(&dir.0.join("wheel-token"), "sk-ant-api03-rotated");
        if proxy_back_on_first {
            let got = migrate_native_login(&c, &key(), a, &dir.0, Import::IfNone).unwrap();
            assert_eq!(got, Migration::Imported);
            assert_eq!(resolved(&c, a, false).unwrap().1, "sk-ant-api03-rotated");
        } else {
            let got = export_native_login(&c, &key(), a, &dir.0).unwrap();
            assert_eq!(got, Export::FilePresent);
            assert!(native_login_status(&c, a).unwrap().is_none());
        }
    }
}
