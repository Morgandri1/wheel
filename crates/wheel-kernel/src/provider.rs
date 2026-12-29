// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Claude credentials the ENGINE holds and uses on an agent's behalf, for the
//! provider proxy (docs/plans/vault-secrets-stay-local.md §5.1).
//!
//! Nothing here goes into a child's environment or files. A native login is
//! kept in `native_logins`, sealed like a vault value and bound to its node.

use std::{
    collections::HashMap,
    ffi::CString,
    io::{Read, Write},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;
use wheel_board::{Harness, SecretValue, Timestamp};

use crate::{
    auth::{self, OauthSession},
    oauth::RefreshFailure,
    vault::{self, VaultKey},
};

/// How the proxy presents a credential to the provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    ApiKey,
    OAuthBearer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderSource {
    Vault(Uuid),
    NativeLogin,
}

#[derive(Debug, Clone)]
pub struct ProviderCredential {
    pub kind: ProviderKind,
    /// The API key, setup token or access token. Never a refresh token.
    pub value: SecretValue,
    pub source: ProviderSource,
}

/// The Claude credential `agent` runs on, or `None` if it has none.
///
/// A wired vault wins over the node's own login, and an API key over an OAuth
/// token, as the CLI itself decides when both reach its environment. As at
/// spawn, `use_fallback` takes the credential from the fallback vault alone,
/// and otherwise that vault is left out.
///
/// A vault login is returned as stored: renewing it stays the supervisor's,
/// which `source` lets the caller find.
pub fn provider_credential(
    conn: &Connection,
    vk: &VaultKey,
    agent: Uuid,
    use_fallback: bool,
) -> Result<Option<ProviderCredential>> {
    if let Some(found) = vault_credential(conn, vk, agent, use_fallback)? {
        return Ok(Some(found));
    }
    if use_fallback {
        return Ok(None);
    }
    load(conn, vk, agent)?.map(|l| l.credential()).transpose()
}

fn vault_credential(
    conn: &Connection,
    vk: &VaultKey,
    agent: Uuid,
    use_fallback: bool,
) -> Result<Option<ProviderCredential>> {
    if let Some(a) = vault::find_ambiguity(conn, agent, None)? {
        bail!(a);
    }
    let fallback = vault::fallback_vault(conn, agent)?.map(|(id, _)| id);
    // Best first. A vault holding both a stored login and a pasted token
    // exports the login, so it outranks the token here too.
    let ranked = [
        ("ANTHROPIC_API_KEY", ProviderKind::ApiKey),
        (wheel_board::CLAUDE_OAUTH_SESSION, ProviderKind::OAuthBearer),
        ("CLAUDE_CODE_OAUTH_TOKEN", ProviderKind::OAuthBearer),
    ];
    let wired: Vec<Uuid> = vault::wired_vaults(conn, agent)?
        .into_iter()
        .map(|(id, _)| id)
        .filter(|id| (Some(*id) == fallback) == use_fallback)
        .collect();
    for (key, kind) in ranked {
        for &id in &wired {
            let Some(stored) = vault::get(conn, vk, id, key)? else {
                continue;
            };
            let (_, value) = vault::env_pair(key, stored)?;
            return Ok(Some(ProviderCredential {
                kind,
                value: SecretValue::new(value),
                source: ProviderSource::Vault(id),
            }));
        }
    }
    Ok(None)
}

/// A login of the node's own, as the engine stores it.
enum NativeLogin {
    ApiKey(SecretValue),
    /// A pasted long-lived token, which nothing can renew.
    OauthToken(SecretValue),
    Session(OauthSession),
}

impl NativeLogin {
    fn tag(&self) -> &'static str {
        match self {
            Self::ApiKey(_) => "api_key",
            Self::OauthToken(_) => "oauth_token",
            Self::Session(_) => "session",
        }
    }

    fn sealed_value(&self) -> String {
        match self {
            Self::ApiKey(v) | Self::OauthToken(v) => v.expose().to_string(),
            Self::Session(s) => s.to_vault_value(),
        }
    }

    fn expires_at(&self) -> Option<i64> {
        match self {
            Self::Session(s) => s.expires_at(),
            _ => None,
        }
    }

    fn credential(&self) -> Result<ProviderCredential> {
        let (kind, value) = match self {
            Self::ApiKey(v) => (ProviderKind::ApiKey, v.clone()),
            Self::OauthToken(v) => (ProviderKind::OAuthBearer, v.clone()),
            Self::Session(s) => {
                let token = s.access_token().context("the login has no access token")?;
                (ProviderKind::OAuthBearer, SecretValue::new(token))
            }
        };
        Ok(ProviderCredential {
            kind,
            value,
            source: ProviderSource::NativeLogin,
        })
    }
}

/// Domain-separated from a vault value's `{node}/{key}`.
fn aad(node: Uuid) -> String {
    format!("native-login/{node}")
}

fn store(conn: &Connection, vk: &VaultKey, node: Uuid, login: &NativeLogin) -> Result<()> {
    let (ciphertext, nonce) = vk.seal(&aad(node), &login.sealed_value())?;
    let expires = login
        .expires_at()
        .and_then(vault::millis_to_timestamp)
        .map(|t| t.to_string());
    conn.execute(
        "INSERT INTO native_logins (node_id, kind, ciphertext, nonce, expires_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(node_id) DO UPDATE SET
             kind = excluded.kind, ciphertext = excluded.ciphertext, nonce = excluded.nonce,
             expires_at = excluded.expires_at, updated_at = excluded.updated_at,
             handed_back = 0",
        params![
            node.to_string(),
            login.tag(),
            ciphertext,
            nonce,
            expires,
            Timestamp::now().to_string()
        ],
    )?;
    Ok(())
}

fn load(conn: &Connection, vk: &VaultKey, node: Uuid) -> Result<Option<NativeLogin>> {
    let row: Option<(String, Vec<u8>, Vec<u8>)> = conn
        .query_row(
            "SELECT kind, ciphertext, nonce FROM native_logins WHERE node_id = ?1",
            params![node.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((kind, ciphertext, nonce)) = row else {
        return Ok(None);
    };
    let value = vk.open(&aad(node), &ciphertext, &nonce)?;
    Ok(Some(match kind.as_str() {
        "api_key" => NativeLogin::ApiKey(SecretValue::new(value)),
        "oauth_token" => NativeLogin::OauthToken(SecretValue::new(value)),
        "session" => NativeLogin::Session(OauthSession::from_vault_value(&value)?),
        other => bail!("unknown stored login kind {other:?}"),
    }))
}

/// What the engine holds for a node, without opening it, for its auth status.
/// Once a login has moved here the node's config dir no longer shows one.
pub fn native_login_status(
    conn: &Connection,
    node: Uuid,
) -> Result<Option<(ProviderKind, Option<Timestamp>)>> {
    let row: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT kind, expires_at FROM native_logins WHERE node_id = ?1",
            params![node.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(row.map(|(kind, expires)| {
        let kind = match kind.as_str() {
            "api_key" => ProviderKind::ApiKey,
            _ => ProviderKind::OAuthBearer,
        };
        (
            kind,
            expires.and_then(|t| Timestamp::parse_rfc3339(&t).ok()),
        )
    }))
}

/// Sign the node out. Returns whether there was a login.
pub fn delete_native_login(conn: &Connection, node: Uuid) -> Result<bool> {
    let n = conn.execute(
        "DELETE FROM native_logins WHERE node_id = ?1",
        params![node.to_string()],
    )?;
    Ok(n > 0)
}

/// What to do with a login file when the engine already holds one for the node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Import {
    /// Keep the engine's. The agent can write its own config dir, so a file
    /// that turns up later must not change which account it runs as. For the
    /// migration at start.
    IfNone,
    /// Take the file's. Only straight after a sign-in the operator completed.
    Replace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Migration {
    Imported,
    /// Files were removed; the engine's own login was kept.
    Discarded,
    NoFiles,
}

const STORE_FILE: &str = ".credentials.json";
const TOKEN_FILE: &str = "wheel-token";
const CONFIG_FILE: &str = ".claude.json";
const MAX_BYTES: u64 = 64 * 1024;

/// Move a Claude node's login out of its config dir into engine storage and
/// delete the files. Call before the harness starts.
///
/// Takes `.credentials.json` (in either layout the CLI writes) and the pasted
/// `wheel-token`, which wins when both are there, as it does in a child's
/// environment. A file that holds no usable login is an error and stays, unless
/// the engine already holds one.
///
/// Every file is reached without following a symlink: the agent can write this
/// directory, and a link to a sibling's would otherwise read and then delete
/// the sibling's login.
pub fn migrate_native_login(
    conn: &Connection,
    vk: &VaultKey,
    node: Uuid,
    config_dir: &Path,
    import: Import,
) -> Result<Migration> {
    let Some(top) = Dir::open(config_dir)? else {
        keep_engine_copy(conn, node)?;
        return Ok(Migration::NoFiles);
    };
    let nested = top.subdir(".claude")?;
    let mut stores = vec![&top];
    stores.extend(nested.as_ref());

    let token = top.read(TOKEN_FILE)?;
    let mut sessions = Vec::new();
    for dir in &stores {
        sessions.extend(dir.read(STORE_FILE)?);
    }
    if token.is_none() && sessions.is_empty() {
        keep_engine_copy(conn, node)?;
        return Ok(Migration::NoFiles);
    }

    // A login an export already wrote out is the file's from then on: the CLI
    // may have rotated its refresh token since.
    let keep = import == Import::IfNone && handed_back(conn, node)? == Some(false);
    let outcome = if keep {
        Migration::Discarded
    } else {
        let login = match token {
            Some((raw, _)) if !raw.trim().is_empty() => pasted(raw.trim()),
            _ => newest_session(sessions, &top)?,
        };
        // Stored before anything is deleted, so a crash loses nothing.
        store(conn, vk, node, &login)?;
        Migration::Imported
    };

    top.remove(TOKEN_FILE)?;
    for dir in stores {
        dir.remove(STORE_FILE)?;
    }
    Ok(outcome)
}

/// `None` when the engine holds no login for the node.
fn handed_back(conn: &Connection, node: Uuid) -> Result<Option<bool>> {
    Ok(conn
        .query_row(
            "SELECT handed_back FROM native_logins WHERE node_id = ?1",
            params![node.to_string()],
            |r| r.get(0),
        )
        .optional()?)
}

fn set_handed_back(conn: &Connection, node: Uuid, yes: bool) -> Result<()> {
    conn.execute(
        "UPDATE native_logins SET handed_back = ?2 WHERE node_id = ?1",
        params![node.to_string(), yes],
    )?;
    Ok(())
}

/// No files, so an export that began never wrote them.
fn keep_engine_copy(conn: &Connection, node: Uuid) -> Result<()> {
    set_handed_back(conn, node, false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Export {
    /// Written to the node's config dir and dropped from engine storage.
    Written,
    /// The node already has a login file, which was left alone.
    FilePresent,
    NothingStored,
}

/// The way back when the provider proxy is off: put the login the engine holds
/// where the CLI looks for it, mode 0600. Call before the harness starts.
///
/// The engine's copy goes only once the file is durably written. A login file
/// already there is never overwritten; after an operator signs in with the
/// proxy off, drop the old copy with [`delete_native_login`].
pub fn export_native_login(
    conn: &Connection,
    vk: &VaultKey,
    node: Uuid,
    config_dir: &Path,
) -> Result<Export> {
    let Some(login) = load(conn, vk, node)? else {
        return Ok(Export::NothingStored);
    };
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(config_dir)?;
    }
    let dir = Dir::open(config_dir)?.context("the node's config dir is gone")?;
    let nested = dir.subdir(".claude")?;
    let present = dir.has(TOKEN_FILE)?
        || dir.has(STORE_FILE)?
        || nested.map_or(Ok(false), |d| d.has(STORE_FILE))?;
    if present {
        // An export that stopped between its write and its delete.
        if handed_back(conn, node)? == Some(true) {
            delete_native_login(conn, node)?;
        }
        return Ok(Export::FilePresent);
    }

    set_handed_back(conn, node, true)?;
    match &login {
        NativeLogin::ApiKey(v) | NativeLogin::OauthToken(v) => dir.write(TOKEN_FILE, v.expose())?,
        NativeLogin::Session(s) => {
            let mut doc: serde_json::Value = serde_json::from_str(&s.to_vault_value())?;
            let account = doc.as_object_mut().and_then(|d| d.remove("oauthAccount"));
            // First, so that the credential file's presence means all is there.
            if let Some(account) = account.filter(|_| !dir.has(CONFIG_FILE).unwrap_or(true)) {
                let config = serde_json::json!({ "oauthAccount": account });
                dir.write(CONFIG_FILE, &config.to_string())?;
            }
            dir.write(STORE_FILE, &doc.to_string())?;
        }
    }
    delete_native_login(conn, node)?;
    Ok(Export::Written)
}

fn pasted(token: &str) -> NativeLogin {
    let value = SecretValue::new(token);
    match auth::classify_token(token, Harness::Claude) {
        wheel_board::CredentialKind::OauthToken => NativeLogin::OauthToken(value),
        _ => NativeLogin::ApiKey(value),
    }
}

fn newest_session(mut found: Vec<(String, SystemTime)>, top: &Dir) -> Result<NativeLogin> {
    found.sort_by_key(|(_, modified)| std::cmp::Reverse(*modified));
    let (raw, _) = found
        .into_iter()
        .next()
        .context("the node's login files are empty")?;
    let mut doc: serde_json::Value =
        serde_json::from_str(&raw).context("the node's .credentials.json is not JSON")?;
    // Whose login it is lives beside it, in the CLI's own config file.
    if let Some(account) = top
        .read_capped(CONFIG_FILE, 4 * 1024 * 1024)
        .ok()
        .flatten()
        .and_then(|(c, _)| serde_json::from_str::<serde_json::Value>(&c).ok())
        .and_then(|c| c.get("oauthAccount").cloned())
    {
        doc["oauthAccount"] = account;
    }
    let session = OauthSession::from_vault_value(&doc.to_string())
        .context("the node's .credentials.json holds no claude.ai login")?;
    if session.access_token().is_none() {
        bail!("the node's .credentials.json holds no access token");
    }
    Ok(NativeLogin::Session(session))
}

/// A directory held open, so what is read and deleted in it cannot be moved
/// elsewhere by swapping a path component.
struct Dir(OwnedFd);

impl Dir {
    fn open(path: &Path) -> Result<Option<Self>> {
        use std::os::unix::ffi::OsStrExt;
        let c = CString::new(path.as_os_str().as_bytes())?;
        Self::opened(libc::AT_FDCWD, &c).with_context(|| format!("opening {}", path.display()))
    }

    fn subdir(&self, name: &str) -> Result<Option<Self>> {
        Self::opened(self.0.as_raw_fd(), &CString::new(name)?)
            .with_context(|| format!("opening {name} in the node's config dir"))
    }

    fn opened(at: i32, path: &CString) -> std::io::Result<Option<Self>> {
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `path` is NUL-terminated and outlives the call.
        let fd = unsafe { libc::openat(at, path.as_ptr(), flags) };
        if fd < 0 {
            return none_if_missing(std::io::Error::last_os_error());
        }
        // SAFETY: a descriptor this call just opened and nothing else owns.
        Ok(Some(Self(unsafe { OwnedFd::from_raw_fd(fd) })))
    }

    fn read(&self, name: &str) -> Result<Option<(String, SystemTime)>> {
        self.read_capped(name, MAX_BYTES)
    }

    fn read_capped(&self, name: &str, cap: u64) -> Result<Option<(String, SystemTime)>> {
        let c = CString::new(name)?;
        // O_NONBLOCK so a planted FIFO cannot hang the start.
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        // SAFETY: `c` is NUL-terminated and outlives the call.
        let fd = unsafe { libc::openat(self.0.as_raw_fd(), c.as_ptr(), flags) };
        if fd < 0 {
            return none_if_missing(std::io::Error::last_os_error())
                .with_context(|| format!("opening {name}"));
        }
        // SAFETY: a descriptor this call just opened and nothing else owns.
        let file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() > cap {
            bail!("{name} is not a credential file");
        }
        let mut out = String::new();
        file.take(cap).read_to_string(&mut out)?;
        Ok(Some((out, meta.modified()?)))
    }

    /// Whether anything, a symlink included, is at `name`.
    fn has(&self, name: &str) -> Result<bool> {
        let c = CString::new(name)?;
        // SAFETY: an all-zero `stat` is a valid value for the call to fill.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        let flags = libc::AT_SYMLINK_NOFOLLOW;
        // SAFETY: `c` is NUL-terminated and `stat` is writable for the call.
        if unsafe { libc::fstatat(self.0.as_raw_fd(), c.as_ptr(), &mut stat, flags) } == 0 {
            return Ok(true);
        }
        let found = none_if_missing::<()>(std::io::Error::last_os_error())
            .with_context(|| format!("looking for {name}"))?;
        Ok(found.is_some())
    }

    /// Replace `name` with `contents`, mode 0600, durable on return.
    fn write(&self, name: &str, contents: &str) -> Result<()> {
        let tmp_name = format!("{name}.wheel-tmp");
        self.remove(&tmp_name)?;
        let tmp = CString::new(tmp_name)?;
        let target = CString::new(name)?;
        let flags =
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let mode: libc::c_uint = 0o600;
        // SAFETY: `tmp` is NUL-terminated and outlives the call.
        let fd = unsafe { libc::openat(self.0.as_raw_fd(), tmp.as_ptr(), flags, mode) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| format!("writing {name}"));
        }
        // SAFETY: a descriptor this call just opened and nothing else owns.
        let mut file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        // The umask may have narrowed the mode.
        file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        let at = self.0.as_raw_fd();
        // SAFETY: both names are NUL-terminated and outlive the call.
        if unsafe { libc::renameat(at, tmp.as_ptr(), at, target.as_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("installing {name}"));
        }
        std::fs::File::from(self.0.try_clone()?).sync_all()?;
        Ok(())
    }

    /// Removing a symlink removes the link, never what it points at.
    fn remove(&self, name: &str) -> Result<()> {
        let c = CString::new(name)?;
        // SAFETY: `c` is NUL-terminated and outlives the call.
        if unsafe { libc::unlinkat(self.0.as_raw_fd(), c.as_ptr(), 0) } != 0 {
            none_if_missing::<()>(std::io::Error::last_os_error())
                .with_context(|| format!("deleting {name}"))?;
        }
        Ok(())
    }
}

fn none_if_missing<T>(e: std::io::Error) -> std::io::Result<Option<T>> {
    match e.kind() {
        std::io::ErrorKind::NotFound => Ok(None),
        _ => Err(e),
    }
}

/// Renew with this much left.
const LEAD: Duration = Duration::from_secs(30 * 60);
/// No second exchange for a login sooner than this after one that failed.
const RETRY_FLOOR: Duration = Duration::from_secs(60);

struct Failed {
    refresh_token: SecretValue,
    at: Instant,
    failure: RefreshFailure,
}

/// Renews native logins. Keep one per engine: a refresh token is single-use,
/// so every renewal of a node's login has to pass through the same lock.
pub struct NativeRefresher {
    /// The CLI that performs the exchange.
    program: String,
    lead: Duration,
    timeout: Duration,
    retry_floor: Duration,
    locks: Mutex<HashMap<Uuid, Arc<AsyncMutex<()>>>>,
    failed: Mutex<HashMap<Uuid, Failed>>,
}

impl NativeRefresher {
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            lead: LEAD,
            timeout: crate::oauth::REFRESH_TIMEOUT,
            retry_floor: RETRY_FLOOR,
            locks: Mutex::default(),
            failed: Mutex::default(),
        }
    }

    /// The node's own credential, renewed first if it is within the lead of
    /// lapsing, or if it is the one the provider just answered 401 to
    /// (`rejected`). N turns rejected on one token cost one exchange.
    ///
    /// The exchange runs in a fresh 0700 directory under `scratch`, which must
    /// be out of every child's reach.
    ///
    /// If it fails while the current token still has life and was not the
    /// rejected one, that token is returned.
    pub async fn credential(
        &self,
        db: &Mutex<Connection>,
        vk: &VaultKey,
        node: Uuid,
        scratch: &Path,
        rejected: Option<&SecretValue>,
    ) -> Result<Option<ProviderCredential>, RefreshFailure> {
        let lock = self.locks.lock().unwrap().entry(node).or_default().clone();
        let _held = lock.lock().await;

        let Some(login) = load(&db.lock().unwrap(), vk, node).map_err(ours)? else {
            return Ok(None);
        };
        let current = login.credential().map_err(ours)?;
        let refused = rejected.is_some_and(|r| r.expose() == current.value.expose());
        let session = match login {
            NativeLogin::Session(s) => s,
            _ if refused => return Err(dead("the provider rejected this node's stored key")),
            _ => return Ok(Some(current)),
        };
        let left = session.expires_at().map(|e| e - now_ms());
        let due = left.is_some_and(|l| l <= self.lead.as_millis() as i64);
        // A rejected token that is no longer the stored one was already renewed.
        if !refused && (rejected.is_some() || !due) {
            return Ok(Some(current));
        }

        match self.renew(db, vk, node, scratch, &session).await {
            Ok(renewed) => Ok(Some(renewed)),
            Err(_) if !refused && left.is_some_and(|l| l > 0) => Ok(Some(current)),
            Err(failure) => Err(failure),
        }
    }

    async fn renew(
        &self,
        db: &Mutex<Connection>,
        vk: &VaultKey,
        node: Uuid,
        scratch: &Path,
        prev: &OauthSession,
    ) -> Result<ProviderCredential, RefreshFailure> {
        let Some(refresh) = prev.refresh_token().filter(|_| prev.is_refreshable()) else {
            return Err(dead("this login cannot be renewed; sign in again"));
        };
        if let Some(last) = self.failed.lock().unwrap().get(&node) {
            let same = last.refresh_token.expose() == refresh;
            if same && (last.failure.permanent || last.at.elapsed() < self.retry_floor) {
                return Err(last.failure.clone());
            }
        }
        let outcome = self.exchange(db, vk, node, scratch, prev, refresh).await;
        let mut failed = self.failed.lock().unwrap();
        match &outcome {
            Ok(_) => {
                failed.remove(&node);
            }
            Err(failure) => {
                failed.insert(
                    node,
                    Failed {
                        refresh_token: SecretValue::new(refresh),
                        at: Instant::now(),
                        failure: failure.clone(),
                    },
                );
            }
        }
        outcome
    }

    async fn exchange(
        &self,
        db: &Mutex<Connection>,
        vk: &VaultKey,
        node: Uuid,
        scratch: &Path,
        prev: &OauthSession,
        refresh: &str,
    ) -> Result<ProviderCredential, RefreshFailure> {
        let dir = private_dir(scratch).map_err(ours)?;
        crate::oauth::refresh_via_cli(&self.program, &dir.0, refresh, &prev.scopes(), self.timeout)
            .await?;
        let mut next = auth::read_session(&dir.0).map_err(ours)?;
        next.carry_forward(prev);
        auth::check_refresh(prev, &next, now_ms()).map_err(|why| RefreshFailure {
            reason: format!("the renewed login was refused: {why}"),
            permanent: why.is_permanent(),
            ambiguous: !why.is_permanent(),
        })?;
        next.clamp_expiry(now_ms(), auth::MAX_RECORDED_LIFETIME_MS);

        let conn = db.lock().unwrap();
        // A sign-in during the exchange replaces the login; theirs stands.
        let unchanged = match load(&conn, vk, node).map_err(ours)? {
            Some(NativeLogin::Session(now)) => now.refresh_token() == Some(refresh),
            _ => false,
        };
        if unchanged {
            let renewed = NativeLogin::Session(next);
            store(&conn, vk, node, &renewed).map_err(ours)?;
        }
        load(&conn, vk, node)
            .and_then(|l| l.context("the login was removed while it was renewed"))
            .and_then(|l| l.credential())
            .map_err(ours)
    }
}

fn private_dir(root: &Path) -> Result<auth::ScratchDir> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(root)?;
    std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700))?;
    let dir = root.join(Uuid::new_v4().to_string());
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    Ok(auth::ScratchDir(dir))
}

/// A failure on our side of the exchange: worth another try.
fn ours(e: anyhow::Error) -> RefreshFailure {
    RefreshFailure {
        reason: format!("{e:#}"),
        permanent: false,
        ambiguous: false,
    }
}

/// Nothing but a new sign-in will help.
fn dead(reason: &str) -> RefreshFailure {
    RefreshFailure {
        reason: reason.to_string(),
        permanent: true,
        ambiguous: false,
    }
}

fn now_ms() -> i64 {
    (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

#[cfg(test)]
#[path = "provider_tests.rs"]
mod tests;
