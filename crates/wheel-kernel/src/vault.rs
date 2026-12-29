// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Vault nodes: secrets at rest, and the credentials an agent runs with.
//!
//! RECONSTRUCTION NOTE (SDK session B): the original of this file was written
//! by another session and destroyed by a `cat >` from mine at 14:40:10. This
//! is rebuilt from its call sites in api/vault_routes.rs, db/board.rs and
//! supervisor/mod.rs, so the API is exact even where the prose is not.
//!
//! Two rules shape everything here.
//!
//! **A value goes in and never comes back out to the operator.** `PUT` writes,
//! the board returns key NAMES only, and the only readers are the child
//! processes wired to the vault. There is no route that returns a value to a
//! UI, because a UI that can display a secret is a UI that can leak one.
//!
//! **An ambiguous credential is refused, never resolved.** An agent wired to
//! two vaults that both define `ANTHROPIC_API_KEY` has no defensible answer:
//! choosing either silently bills a real person's account. So it is refused at
//! all three doors the ambiguity can walk through — the wire, the write, and
//! the spawn.

use aes_gcm::{
    aead::{Aead, KeyInit, OsRng, Payload},
    AeadCore, Aes256Gcm, Key, Nonce,
};
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use rusqlite::{params, Connection, OptionalExtension};
use uuid::Uuid;
use wheel_board::InjectKey;
use wheel_board::{NodeType, WireType};

use crate::db::board;

/// Said when a project has no vault key at all — a provisioning gap in
/// whatever spawned this engine, not something the caller did wrong.
///
/// This lives in the kernel rather than in the supervisor, because the
/// Workflow Builder needs it too and the Builder is an extension that does not
/// require the supervisor. One fact, one place.
pub const NO_VAULT_KEY: &str =
    "this engine started without WHEEL_VAULT_KEY, so secrets cannot be stored or read";

/// Said when the key is present but not a key. Different cause, different fix,
/// so it must not collapse into the message above.
pub const BAD_VAULT_KEY: &str =
    "this engine started with an unusable WHEEL_VAULT_KEY (expected base64 of 32 bytes), \
     so secrets cannot be stored or read";

/// The project's data-encryption key, from `WHEEL_VAULT_KEY`.
///
/// `Clone` so a [`SecretStore`](wheel_core::SecretStore) adapter can hold
/// one per vault without a second copy of the key material being derived: an
/// `Aes256Gcm` is a small, cheap, immutable handle, and the alternative (an
/// `Arc<VaultKey>`) would only move the clone one level out.
#[derive(Clone)]
pub struct VaultKey {
    cipher: Aes256Gcm,
}

impl VaultKey {
    pub fn from_base64(raw: &str) -> Result<Self> {
        let bytes = B64
            .decode(raw.trim())
            .context("WHEEL_VAULT_KEY must be base64")?;
        if bytes.len() != 32 {
            bail!(
                "WHEEL_VAULT_KEY must decode to 32 bytes for AES-256, got {}",
                bytes.len()
            );
        }
        Ok(Self {
            cipher: Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&bytes)),
        })
    }
}

/// Associated data binding a ciphertext to the exact row it belongs in, so a
/// value lifted from one vault cannot be pasted into another and still decrypt.
fn aad(node: Uuid, key: &str) -> String {
    format!("{node}/{key}")
}

pub fn put(conn: &Connection, vk: &VaultKey, node: Uuid, key: &str, value: &str) -> Result<()> {
    put_with_expiry(conn, vk, node, key, value, None)
}

/// Store a value along with when it stops working, if that is known.
///
/// The expiry travels WITH the value rather than in a side table: a credential
/// copied out of a login is only useful to the UI if "what is stored" and
/// "until when" cannot drift apart.
pub fn put_with_expiry(
    conn: &Connection,
    vk: &VaultKey,
    node: Uuid,
    key: &str,
    value: &str,
    expires_at: Option<wheel_board::Timestamp>,
) -> Result<()> {
    if let Some(why) = reserved_for_readers(conn, node, key)? {
        bail!("{key} cannot be stored: the name is reserved, {why}");
    }
    let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
    let ct = vk
        .cipher
        .encrypt(
            &nonce,
            Payload {
                msg: value.as_bytes(),
                aad: aad(node, key).as_bytes(),
            },
        )
        .map_err(|_| anyhow::anyhow!("could not encrypt the value"))?;
    conn.execute(
        "INSERT INTO vault_values (node_id, key, ciphertext, nonce, updated_at, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(node_id, key) DO UPDATE SET
             ciphertext = excluded.ciphertext,
             nonce = excluded.nonce,
             updated_at = excluded.updated_at,
             expires_at = excluded.expires_at",
        params![
            node.to_string(),
            key,
            ct,
            nonce.to_vec(),
            wheel_board::Timestamp::now().to_string(),
            expires_at.map(|t| t.to_string())
        ],
    )?;
    Ok(())
}

/// When a stored credential stops working, if the store knew.
///
/// `None` covers both "durable" and "nobody told us", which are different
/// facts -- so callers report absence as unknown rather than as safe.
pub fn expiry_of(
    conn: &Connection,
    node: Uuid,
    key: &str,
) -> Result<Option<wheel_board::Timestamp>> {
    let raw: Option<Option<String>> = conn
        .query_row(
            "SELECT expires_at FROM vault_values WHERE node_id = ?1 AND key = ?2",
            params![node.to_string(), key],
            |r| r.get(0),
        )
        .optional()?;
    Ok(raw
        .flatten()
        .and_then(|s| wheel_board::Timestamp::parse_rfc3339(&s).ok()))
}

/// The vault, key and expiry of the credential an agent would actually run
/// with, so the UI can name the account AND say when it lapses.
pub fn credential_detail(
    conn: &Connection,
    agent: Uuid,
    harness: wheel_board::Harness,
) -> Result<Option<(String, String, Option<wheel_board::Timestamp>)>> {
    let recognised: &[&str] = match harness {
        wheel_board::Harness::Claude => &["CLAUDE_CODE_OAUTH_TOKEN", "ANTHROPIC_API_KEY"],
        wheel_board::Harness::Codex => &["CODEX_API_KEY"],
    };
    // The account an agent normally runs as, so not its standby.
    let standby = fallback_vault(conn, agent)?.map(|(id, _)| id);
    for wire in wired_vaults(conn, agent)? {
        if Some(wire.id) == standby {
            continue;
        }
        // STORED values only, not declared or merely selected keys. A vault
        // that lists ANTHROPIC_API_KEY but holds no value for it supplies
        // nothing: reporting it tells the operator the agent is authenticated,
        // and then starts a child with no credential at all, which fails on
        // its first request for a reason the UI has just denied.
        let stored = list_keys(conn, wire.id)?;
        for (name, key) in wire.delivers(&stored) {
            if recognised.contains(&name) {
                let expires = expiry_of(conn, wire.id, key)?;
                return Ok(Some((wire.name.clone(), key.to_string(), expires)));
            }
        }
    }
    Ok(None)
}

pub fn get(conn: &Connection, vk: &VaultKey, node: Uuid, key: &str) -> Result<Option<String>> {
    let row: Option<(Vec<u8>, Vec<u8>)> = conn
        .query_row(
            "SELECT ciphertext, nonce FROM vault_values WHERE node_id = ?1 AND key = ?2",
            params![node.to_string(), key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((ct, nonce)) = row else {
        return Ok(None);
    };
    let pt = vk
        .cipher
        .decrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: &ct,
                aad: aad(node, key).as_bytes(),
            },
        )
        .map_err(|_| {
            anyhow::anyhow!("could not decrypt {key}: wrong key, or the value was tampered with")
        })?;
    Ok(Some(
        String::from_utf8(pt).context("a stored secret was not valid utf-8")?,
    ))
}

pub fn delete(conn: &Connection, node: Uuid, key: &str) -> Result<bool> {
    let n = conn.execute(
        "DELETE FROM vault_values WHERE node_id = ?1 AND key = ?2",
        params![node.to_string(), key],
    )?;
    Ok(n > 0)
}

/// Keys a vault DECLARES, from its node config.
///
/// Ambiguity is judged on these rather than on stored values, because a wire
/// is refused before any value exists: a vault that declares
/// `ANTHROPIC_API_KEY` is going to supply it, and telling the operator so at
/// the moment they draw the wire beats telling them at the first `PUT`.
fn declared_keys(conn: &Connection, node: Uuid) -> Result<Vec<String>> {
    Ok(match board::get(conn, node)? {
        Some(n) => match n.config {
            wheel_board::NodeConfig::Vault(v) => v.keys,
            _ => Vec::new(),
        },
        None => Vec::new(),
    })
}

/// Everything a vault might supply: what it declares, plus anything actually
/// stored. The two are kept in step on write, so this is belt and braces —
/// but a key present in only one of them is still a key the agent would get.
///
/// Test-only: the production paths (`find_ambiguity`, `find_declared_overlap`)
/// take the two key sources separately, so the union exists to assert in the
/// vault tests that the two agree.
#[cfg(test)]
fn offered_keys(conn: &Connection, node: Uuid) -> Result<Vec<String>> {
    let mut keys = declared_keys(conn, node)?;
    for k in list_keys(conn, node)? {
        if !keys.contains(&k) {
            keys.push(k);
        }
    }
    keys.sort();
    Ok(keys)
}

/// Key NAMES only. This is what the board and `wheel secret list` may show.
pub fn list_keys(conn: &Connection, node: Uuid) -> Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT key FROM vault_values WHERE node_id = ?1 ORDER BY key")?;
    let keys = stmt
        .query_map(params![node.to_string()], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(keys)
}

/// Every agent with a `read` wire to this vault.
pub fn agents_reading(conn: &Connection, vault: Uuid) -> Result<Vec<Uuid>> {
    let mut stmt = conn.prepare("SELECT from_id FROM wires WHERE to_id = ?1 AND type = 'read'")?;
    let ids: Vec<String> = stmt
        .query_map(params![vault.to_string()], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    drop(stmt);
    let mut out = Vec::new();
    for id in ids {
        if let Ok(uuid) = Uuid::parse_str(&id) {
            if let Some(n) = board::get(conn, uuid)? {
                if n.node_type() == NodeType::Agent {
                    out.push(uuid);
                }
            }
        }
    }
    Ok(out)
}

/// One vault a node reads, and how.
struct Wired {
    id: Uuid,
    name: String,
    /// `None` is `read` mode.
    inject: Option<Vec<InjectKey>>,
}

impl Wired {
    /// `(variable, vault key)` for each of `stored` this wire delivers.
    fn delivers<'a>(&'a self, stored: &'a [String]) -> Vec<(&'a str, &'a str)> {
        match &self.inject {
            None => stored.iter().map(|k| (slot(k), k.as_str())).collect(),
            Some(keys) => keys
                .iter()
                .filter(|k| stored.contains(&k.key))
                .map(|k| (k.env_name(), k.key.as_str()))
                .collect(),
        }
    }

    /// The variables this wire claims, given what the vault `offers`. A
    /// selection claims its names whether or not the value is there yet.
    fn claims(&self, offers: &[String]) -> Vec<String> {
        match &self.inject {
            None => offers.iter().map(|k| slot(k).to_string()).collect(),
            Some(keys) => keys.iter().map(|k| k.env_name().to_string()).collect(),
        }
    }
}

/// Vaults a node may read, ordered by name so the ambiguity an operator is
/// shown is the same one every time rather than depending on wire insertion
/// order.
fn wired_vaults(conn: &Connection, node: Uuid) -> Result<Vec<Wired>> {
    let Some(node) = board::get(conn, node)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for w in &node.wires {
        if w.wire_type != WireType::Read {
            continue;
        }
        if let Some(t) = board::get(conn, w.to)? {
            if t.node_type() == NodeType::Vault {
                out.push(Wired {
                    id: t.id,
                    name: t.name.to_string(),
                    inject: w.inject.clone(),
                });
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// The wire `node` has to `vault`, or why it has none.
fn wire_to(conn: &Connection, node: Uuid, vault: Uuid) -> Result<Option<Wired>> {
    Ok(wired_vaults(conn, node)?
        .into_iter()
        .find(|w| w.id == vault))
}

/// May `node` fetch `vault`'s values itself (`secret get`)? Only over a `read`
/// wire, whether the caller is the CLI, MCP or a script.
pub fn check_secret_get(conn: &Connection, node: Uuid, vault: Uuid) -> Result<(), String> {
    match wire_to(conn, node, vault).map_err(|e| e.to_string())? {
        Some(w) if w.inject.is_none() => Ok(()),
        Some(w) => Err(format!(
            "vault {} is wired as inject: its values are given only as environment variables",
            w.name
        )),
        None => Err("no wire to that vault".into()),
    }
}

/// The key names `secret list` shows: all of them on a `read` wire, only the
/// selected ones on an `inject` wire.
pub fn listable_keys(conn: &Connection, node: Uuid, vault: Uuid) -> Result<Vec<String>> {
    let Some(wire) = wire_to(conn, node, vault)? else {
        return Ok(Vec::new());
    };
    let mut keys = list_keys(conn, vault)?;
    if let Some(selected) = &wire.inject {
        keys.retain(|k| selected.iter().any(|s| &s.key == k));
    }
    Ok(keys)
}

/// May the engine use `key` of `vault` on `node`'s behalf (a tool fill, a
/// workspace's git credential)? `inject` never lets a node use more than it
/// lists. Call it each time, since a wire can be narrowed at any moment.
pub fn check_key_selected(
    conn: &Connection,
    node: Uuid,
    vault: Uuid,
    key: &str,
) -> Result<(), String> {
    let Some(wire) = wire_to(conn, node, vault).map_err(|e| e.to_string())? else {
        return Err("no wire to that vault".into());
    };
    match &wire.inject {
        Some(keys) if !keys.iter().any(|k| k.key == key) => Err(format!(
            "key {key} is not selected on the inject wire to vault {}",
            wire.name
        )),
        _ => Ok(()),
    }
}

/// The name of a vault, other than `exclude`, that already supplies this agent
/// the variable a new `key` in `exclude` would arrive as.
///
/// Stored-only on a `read` wire (028 face 5, extended to the PUT path): a vault
/// that merely *declares* `key` is not a competing credential. An `inject`
/// wire's selection counts either way. A vault the agent takes by `inject`
/// adds nothing on a PUT: its selection was judged when the wire was set.
pub fn supplies_key(
    conn: &Connection,
    agent: Uuid,
    key: &str,
    exclude: Uuid,
) -> Result<Option<String>> {
    competing(conn, agent, key, exclude, list_keys)
}

fn competing(
    conn: &Connection,
    node: Uuid,
    key: &str,
    exclude: Uuid,
    offers: impl Fn(&Connection, Uuid) -> Result<Vec<String>>,
) -> Result<Option<String>> {
    let wired = wired_vaults(conn, node)?;
    if wired.iter().any(|w| w.id == exclude && w.inject.is_some()) {
        return Ok(None);
    }
    for wire in wired {
        if wire.id != exclude
            && wire
                .claims(&offers(conn, wire.id)?)
                .iter()
                .any(|n| n == slot(key))
        {
            return Ok(Some(wire.name));
        }
    }
    Ok(None)
}

/// Why `key` is refused as a name, if anything would export it under that
/// name: only a `read` wire does. A tool gets no environment, and an `inject`
/// wire has its names judged when it is drawn.
fn reserved_for_readers(conn: &Connection, vault: Uuid, key: &str) -> Result<Option<&'static str>> {
    let Some(why) = wheel_board::reserved_env_name(slot(key)) else {
        return Ok(None);
    };
    for (node, ty) in board::wires_to(conn, vault)? {
        let exports = board::get(conn, node)?
            .is_some_and(|n| matches!(n.node_type(), NodeType::Agent | NodeType::Script));
        if exports && board::wire_mode(conn, node, vault, ty)? == Some(None) {
            return Ok(Some(why));
        }
    }
    Ok(None)
}

/// Why `key` may not be stored in `vault`: a `read` wire would export a
/// reserved name, or a node reading this vault would get one variable from two
/// places. The control
/// plane refuses a PUT on either (the second is a 409).
pub fn check_put(conn: &Connection, vault: Uuid, key: &str) -> Result<Result<(), PutRefusal>> {
    if let Some(why) = reserved_for_readers(conn, vault, key)? {
        return Ok(Err(PutRefusal::Reserved {
            key: key.to_string(),
            why,
        }));
    }
    for (node, _) in board::wires_to(conn, vault)? {
        // A tool or an endpoint gets no environment to collide in.
        let takes_env = board::get(conn, node)?.is_some_and(|n| {
            matches!(
                n.node_type(),
                NodeType::Agent | NodeType::Script | NodeType::Mcp
            )
        });
        if !takes_env {
            continue;
        }
        if let Some(other) = competing(conn, node, key, vault, list_keys)? {
            let name = |id| -> Result<String> {
                Ok(board::get(conn, id)?.map_or_else(|| id.to_string(), |n| n.name.to_string()))
            };
            return Ok(Err(PutRefusal::Collision(Ambiguity::new(
                slot(key),
                other,
                name(vault)?,
            ))));
        }
    }
    Ok(Ok(()))
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PutRefusal {
    #[error("{key} cannot be stored: the name is reserved, {why}")]
    Reserved { key: String, why: &'static str },
    #[error(transparent)]
    Collision(Ambiguity),
}

/// The environment variable a vault key ends up as in a child. Two keys with
/// the same slot are the same credential as far as the harness can tell, so
/// ambiguity is judged on the slot, not the name.
pub fn slot(key: &str) -> &str {
    if key == wheel_board::CLAUDE_OAUTH_SESSION {
        "CLAUDE_CODE_OAUTH_TOKEN"
    } else {
        key
    }
}

/// The name of a vault, other than `exclude`, that DECLARES `key` for this
/// agent, whether or not either side has a value yet.
///
/// Non-blocking (028 face 5): surfaced as a create-time warning, never a
/// refusal — [`supplies_key`] is the only thing PUT is allowed to refuse on.
pub fn declares_key(
    conn: &Connection,
    agent: Uuid,
    key: &str,
    exclude: Uuid,
) -> Result<Option<String>> {
    competing(conn, agent, key, exclude, declared_keys)
}

/// A key offered to one agent by two vaults.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "ambiguous {what} {key}: both {first} and {second} supply it; \
         remove it from one, or wire the agent to only one of them"
)]
pub struct Ambiguity {
    pub what: &'static str,
    pub key: String,
    pub first: String,
    pub second: String,
}

impl Ambiguity {
    fn new(name: &str, first: String, second: String) -> Self {
        Self {
            what: if wheel_board::is_credential_key(name) {
                "credential"
            } else {
                "vault key"
            },
            key: name.to_string(),
            first,
            second,
        }
    }
}

/// Find a variable two of a node's vaults would both supply, judging what a
/// `read` wire offers by `keys_of` (declared or stored).
///
/// `adding` judges a wire BEFORE it is set, as `(vault, mode)`, replacing
/// whatever wire the node has to that vault now.
fn find_ambiguity_by(
    conn: &Connection,
    node: Uuid,
    adding: Option<Proposed<'_>>,
    keys_of: impl Fn(&Connection, Uuid) -> Result<Vec<String>>,
) -> Result<Option<Ambiguity>> {
    let mut vaults = wired_vaults(conn, node)?;
    if let Some((new, inject)) = adding {
        if let Some(n) = board::get(conn, new)? {
            if n.node_type() == NodeType::Vault {
                vaults.retain(|w| w.id != new);
                vaults.push(Wired {
                    id: new,
                    name: n.name.to_string(),
                    inject: inject.map(<[_]>::to_vec),
                });
                vaults.sort_by(|a, b| a.name.cmp(&b.name));
            }
        }
    }

    let mut seen: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for wire in vaults {
        for name in wire.claims(&keys_of(conn, wire.id)?) {
            if let Some(first) = seen.get(&name) {
                return Ok(Some(Ambiguity::new(&name, first.clone(), wire.name)));
            }
            seen.insert(name, wire.name.clone());
        }
    }
    Ok(None)
}

/// Find a key two of an agent's vaults both actually HOLD a value for.
///
/// Judged on stored values only, not on declaration: an agent must never run
/// with a real choice between two accounts, but a vault that merely declares
/// a key it has not yet been given is not a competing account. This is the
/// only ambiguity that blocks — a wire creation or an agent start.
pub fn find_ambiguity(
    conn: &Connection,
    node: Uuid,
    adding: Option<Uuid>,
) -> Result<Option<Ambiguity>> {
    find_ambiguity_by(conn, node, unwired(conn, node, adding)?, list_keys)
}

/// A wire not yet set: the vault and its mode.
type Proposed<'a> = (Uuid, Option<&'a [InjectKey]>);

/// `adding` as a `read` wire, when the node has none to that vault yet.
fn unwired(
    conn: &Connection,
    node: Uuid,
    adding: Option<Uuid>,
) -> Result<Option<Proposed<'static>>> {
    Ok(match adding {
        Some(vault) if wire_to(conn, node, vault)?.is_none() => Some((vault, None)),
        _ => None,
    })
}

/// [`find_ambiguity`] as it would be with a wire to `vault` in mode `inject`.
pub(crate) fn find_ambiguity_with(
    conn: &Connection,
    node: Uuid,
    vault: Uuid,
    inject: Option<&[InjectKey]>,
) -> Result<Option<Ambiguity>> {
    find_ambiguity_by(conn, node, Some((vault, inject)), list_keys)
}

/// Find a variable two of a node's vaults both DECLARE, whether or not either
/// has a value yet.
///
/// Non-blocking by design (PM ruling on 028 face 5): declaring a key is a
/// statement of intent, not a competing credential, so this is surfaced as a
/// create-time warning rather than refusing the wire. Skips any pair
/// [`find_ambiguity`] already refuses, since that case never reaches here.
pub fn find_declared_overlap(
    conn: &Connection,
    node: Uuid,
    adding: Option<Uuid>,
) -> Result<Option<Ambiguity>> {
    find_ambiguity_by(conn, node, unwired(conn, node, adding)?, declared_keys)
}

/// [`find_declared_overlap`] with a wire to `vault` in mode `inject`.
pub(crate) fn find_declared_overlap_with(
    conn: &Connection,
    node: Uuid,
    vault: Uuid,
    inject: Option<&[InjectKey]>,
) -> Result<Option<Ambiguity>> {
    find_ambiguity_by(conn, node, Some((vault, inject)), declared_keys)
}

/// What a node's vault wires put in its environment.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SpawnEnv {
    /// Apply these BEFORE the engine's own variables, so the engine wins.
    pub vars: Vec<(String, String)>,
    /// Values a wire delivers that were left out for their name, which the
    /// inspector reports.
    pub skipped: Vec<Skipped>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    pub vault: Uuid,
    pub key: String,
    pub name: String,
    pub reason: &'static str,
}

/// The environment a node's wired vaults give it, per each wire's mode.
///
/// An ambiguity is an error rather than a choice: refusing to start is
/// unhelpful, but running quietly as the wrong account is worse.
pub fn env_for_agent(
    conn: &Connection,
    vk: &VaultKey,
    agent: Uuid,
) -> Result<Vec<(String, String)>> {
    Ok(node_env(conn, vk, agent, |_, _| true)?.vars)
}

fn node_env(
    conn: &Connection,
    vk: &VaultKey,
    node: Uuid,
    include: impl Fn(Uuid, &str) -> bool,
) -> Result<SpawnEnv> {
    if let Some(a) = find_ambiguity(conn, node, None)? {
        bail!(a);
    }
    let mut env = SpawnEnv::default();
    for wire in wired_vaults(conn, node)? {
        let stored = list_keys(conn, wire.id)?;
        for (name, key) in wire.delivers(&stored) {
            if !include(wire.id, name) {
                continue;
            }
            if let Some(reason) = wheel_board::reserved_env_name(name) {
                env.skipped.push(Skipped {
                    vault: wire.id,
                    key: key.to_string(),
                    name: name.to_string(),
                    reason,
                });
                continue;
            }
            if let Some(v) = get(conn, vk, wire.id, key)? {
                env.vars.push((name.to_string(), env_value(key, v)?));
            }
        }
    }
    Ok(env)
}

/// What of a stored value reaches a child. Decided by the VAULT key, whatever
/// variable it arrives as, so a stored login can never be exported whole,
/// refresh token included, by injecting it under another name.
fn env_value(key: &str, value: String) -> Result<String> {
    if key != wheel_board::CLAUDE_OAUTH_SESSION {
        return Ok(value);
    }
    // The access token only. The refresh token stays with the engine: a child
    // that held it would be a second refresher racing the first for a
    // single-use token.
    let session = crate::auth::OauthSession::from_vault_value(&value)?;
    let token = session
        .access_token()
        .ok_or_else(|| anyhow::anyhow!("the stored login has no access token"))?;
    Ok(token.to_string())
}

/// Milliseconds since the epoch, as the credential stores speak, to the
/// RFC3339 this API speaks. Out of range is `None`, never a wrong time.
pub fn millis_to_timestamp(ms: i64) -> Option<wheel_board::Timestamp> {
    time::OffsetDateTime::from_unix_timestamp_nanos((ms as i128) * 1_000_000)
        .ok()
        .map(wheel_board::Timestamp::from)
}

/// The vault supplying this agent a refreshable login as its credential, if
/// one does.
pub fn session_vault_for(conn: &Connection, agent: Uuid) -> Result<Option<Uuid>> {
    let login = (
        slot(wheel_board::CLAUDE_OAUTH_SESSION),
        wheel_board::CLAUDE_OAUTH_SESSION,
    );
    for wire in wired_vaults(conn, agent)? {
        if wire.delivers(&list_keys(conn, wire.id)?).contains(&login) {
            return Ok(Some(wire.id));
        }
    }
    Ok(None)
}

/// Every vault holding a refreshable login, for re-arming renewals at boot.
pub fn session_vaults(conn: &Connection) -> Result<Vec<Uuid>> {
    let mut stmt = conn.prepare("SELECT node_id FROM vault_values WHERE key = ?1")?;
    let ids = stmt
        .query_map(params![wheel_board::CLAUDE_OAUTH_SESSION], |r| {
            r.get::<_, String>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ids
        .into_iter()
        .filter_map(|s| Uuid::parse_str(&s).ok())
        .collect())
}

pub fn get_session(
    conn: &Connection,
    vk: &VaultKey,
    vault: Uuid,
) -> Result<Option<crate::auth::OauthSession>> {
    get(conn, vk, vault, wheel_board::CLAUDE_OAUTH_SESSION)?
        .map(|raw| crate::auth::OauthSession::from_vault_value(&raw))
        .transpose()
}

/// Store a renewed login, but only if the vault still holds the refresh token
/// it was renewed FROM.
///
/// If the operator signed in again while the renewal was in flight, theirs is
/// the login that counts; writing ours over it would put back a lineage they
/// just replaced. Returns whether it wrote.
pub fn replace_session_if(
    conn: &Connection,
    vk: &VaultKey,
    vault: Uuid,
    renewed_from: &str,
    next: &crate::auth::OauthSession,
) -> Result<bool> {
    let current = get_session(conn, vk, vault)?;
    if current.as_ref().and_then(|c| c.refresh_token()) != Some(renewed_from) {
        return Ok(false);
    }
    put_with_expiry(
        conn,
        vk,
        vault,
        wheel_board::CLAUDE_OAUTH_SESSION,
        &next.to_vault_value(),
        next.expires_at().and_then(millis_to_timestamp),
    )?;
    Ok(true)
}

/// Why `vault` cannot be `agent`'s `fallback_vault`, if it cannot.
///
/// It must be a vault the agent ALREADY reads. That is what keeps a fallback
/// from widening anything: with the read wire the agent can already
/// `wheel secret get` every value in it.
pub fn check_fallback(conn: &Connection, agent: Uuid, vault: Uuid) -> Result<(), String> {
    let Some(node) = board::get(conn, vault).map_err(|e| e.to_string())? else {
        return Err(format!(
            "fallback_vault {vault} is not a node on this board"
        ));
    };
    if node.node_type() != NodeType::Vault {
        return Err(format!(
            "fallback_vault {} is {} {} node, not a vault",
            node.name,
            node.node_type().article(),
            node.node_type()
        ));
    }
    let wired = board::wires_from(conn, agent)
        .map_err(|e| e.to_string())?
        .iter()
        .any(|w| w.to == vault && w.wire_type == WireType::Read);
    if !wired {
        return Err(format!(
            "fallback_vault {} must be a vault this agent already has a read wire to; \
             wire it first, then set fallback_vault",
            node.name
        ));
    }
    Ok(())
}

/// The agent's fallback vault as (id, name), if it has one AND still reads it.
///
/// The spawn-time half of [`check_fallback`]: config time is one door, and a
/// wire removed afterwards walks straight past it.
pub fn fallback_vault(conn: &Connection, agent: Uuid) -> Result<Option<(Uuid, String)>> {
    let Some(vault) =
        board::get(conn, agent)?.and_then(|n| n.config.as_agent().and_then(|a| a.fallback_vault))
    else {
        return Ok(None);
    };
    if check_fallback(conn, agent, vault).is_err() {
        return Ok(None);
    }
    Ok(board::get(conn, vault)?.map(|n| (n.id, n.name.to_string())))
}

/// The environment one spawn gets from its wired vaults, with the credential
/// half chosen by which account this spawn runs as.
///
/// Only CREDENTIAL variables are switched; everything else is exported as
/// [`env_for_agent`] would. A normal spawn withholds the fallback vault's
/// credentials, or the harness would pick between two accounts by its own
/// precedence. A fallback spawn exports ONLY the fallback vault's credentials.
/// The ambiguity rule runs first.
pub fn env_for_spawn(
    conn: &Connection,
    vk: &VaultKey,
    agent: Uuid,
    fallback: Option<Uuid>,
    use_fallback: bool,
) -> Result<Vec<(String, String)>> {
    Ok(spawn_env(conn, vk, agent, fallback, use_fallback)?.vars)
}

/// [`env_for_spawn`], also saying what was left out. Scripts and MCP servers
/// take their environment from here too, with no fallback.
pub fn spawn_env(
    conn: &Connection,
    vk: &VaultKey,
    node: Uuid,
    fallback: Option<Uuid>,
    use_fallback: bool,
) -> Result<SpawnEnv> {
    node_env(conn, vk, node, |vault, name| {
        !wheel_board::is_credential_key(name) || (Some(vault) == fallback) == use_fallback
    })
}

/// Blank out any secret that appears in a line bound for a log or transcript.
///
/// Accidental-echo protection ONLY. An agent is untrusted code holding these
/// values in its own environment; if it chooses to transform one before
/// printing it, nothing here catches that. This is not a containment boundary
/// and must not be recorded as one.
pub fn redact(line: &str, secrets: &[String]) -> String {
    let mut out = line.to_string();
    for s in secrets {
        // Very short values would match everywhere and turn a log into noise;
        // a real credential is never this small.
        if s.len() < 8 {
            continue;
        }
        if out.contains(s.as_str()) {
            out = out.replace(s.as_str(), "«redacted»");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use wheel_board::{AgentConfig, NodeConfig, NodeName, Position, VaultConfig};

    fn key() -> VaultKey {
        VaultKey::from_base64(&base64::engine::general_purpose::STANDARD.encode([7u8; 32])).unwrap()
    }

    fn node(name: &str, config: NodeConfig) -> wheel_board::Node {
        wheel_board::Node::new(
            Uuid::new_v4(),
            NodeName::new(name).unwrap(),
            Position::default(),
            config,
        )
    }

    fn vault(name: &str, keys: &[&str]) -> wheel_board::Node {
        node(
            name,
            NodeConfig::Vault(VaultConfig {
                keys: keys.iter().map(|k| k.to_string()).collect(),
            }),
        )
    }

    /// The board is what the UI renders and what every agent can read. A
    /// vault's KEY NAMES belong there; its values never do -- and this is the
    /// path a paste-code login now writes through, so it is worth asserting
    /// rather than assuming.
    #[test]
    fn a_vaulted_credential_is_never_on_the_board() {
        const SECRET: &str = "sk-ant-oat01-this-must-never-appear";
        let c = crate::db::open_memory().unwrap();
        let v = vault("creds", &[]);
        board::create(&c, &v).unwrap();
        put(&c, &key(), v.id, "CLAUDE_CODE_OAUTH_TOKEN", SECRET).unwrap();

        // Whatever the board hands out, in any shape, must not contain it.
        let one = serde_json::to_string(&board::get(&c, v.id).unwrap().unwrap()).unwrap();
        let all = serde_json::to_string(&board::list(&c).unwrap()).unwrap();
        for rendered in [&one, &all] {
            assert!(
                !rendered.contains(SECRET),
                "a vault value reached the board: {rendered}"
            );
        }

        // The KEY NAME is retrievable, because the operator has to see what a
        // vault holds to reason about it. `list_keys` reads what is STORED;
        // the node's declared list is the route's bookkeeping, and the
        // ambiguity checks use the union of the two so a key present in only
        // one of them is still treated as supplied.
        assert_eq!(list_keys(&c, v.id).unwrap(), ["CLAUDE_CODE_OAUTH_TOKEN"]);
        assert_eq!(offered_keys(&c, v.id).unwrap(), ["CLAUDE_CODE_OAUTH_TOKEN"]);

        // And the value is retrievable only through the vault itself.
        assert_eq!(
            get(&c, &key(), v.id, "CLAUDE_CODE_OAUTH_TOKEN")
                .unwrap()
                .unwrap(),
            SECRET
        );
    }

    /// AUTH-declared-key-not-credential. A vault node's config can LIST a key
    /// with no value stored for it — that is the normal state between
    /// creating the vault and the operator pasting the secret in.
    ///
    /// Counting a declared key as a credential told the operator the agent was
    /// authenticated and then started a child with no credential at all, which
    /// fails on its first request for the exact reason the UI had just denied.
    #[test]
    fn a_declared_key_with_no_value_is_not_a_credential() {
        let c = crate::db::open_memory().unwrap();
        // Declared in the config, nothing stored.
        let v = vault("creds", &["ANTHROPIC_API_KEY"]);
        let a = node("worker", NodeConfig::Agent(AgentConfig::default()));
        board::create(&c, &v).unwrap();
        board::create(&c, &a).unwrap();
        board::add_wire(&c, a.id, v.id, wheel_board::WireType::Read, None).unwrap();

        assert_eq!(
            credential_detail(&c, a.id, wheel_board::Harness::Claude).unwrap(),
            None,
            "a declared key supplies nothing until a value is stored"
        );
        // ...and nothing is exported to the child either, so the two agree.
        assert!(env_for_agent(&c, &key(), a.id).unwrap().is_empty());

        // Store the value: NOW it is a credential.
        put(&c, &key(), v.id, "ANTHROPIC_API_KEY", "sk-ant-api03-real").unwrap();
        let (name, k, _) = credential_detail(&c, a.id, wheel_board::Harness::Claude)
            .unwrap()
            .unwrap();
        assert_eq!(name, "creds");
        assert_eq!(k, "ANTHROPIC_API_KEY");

        // Remove it and it stops being one, rather than lingering because the
        // config still lists the name.
        delete(&c, v.id, "ANTHROPIC_API_KEY").unwrap();
        assert_eq!(
            credential_detail(&c, a.id, wheel_board::Harness::Claude).unwrap(),
            None,
            "a removed value must not still read as authenticated"
        );
    }

    /// 028 face 5 (PM overrule): a declared-but-unfilled key must never block
    /// wiring the vault that actually holds the value. `find_ambiguity` is
    /// stored-based, full stop; the declared/declared clash still exists but
    /// only as [`find_declared_overlap`], which is not consulted for a block.
    #[test]
    fn a_declared_but_empty_key_does_not_block_the_vault_with_the_real_value() {
        let c = crate::db::open_memory().unwrap();
        let a = node("worker", NodeConfig::Agent(AgentConfig::default()));
        let v1 = vault("alice", &["ANTHROPIC_API_KEY"]); // declares, never filled
        let v2 = vault("bob", &["ANTHROPIC_API_KEY"]);
        for n in [&a, &v1, &v2] {
            board::create(&c, n).unwrap();
        }
        board::add_wire(&c, a.id, v1.id, wheel_board::WireType::Read, None).unwrap();
        put(&c, &key(), v2.id, "ANTHROPIC_API_KEY", "sk-ant-api03-real").unwrap();

        assert!(
            find_ambiguity(&c, a.id, Some(v2.id)).unwrap().is_none(),
            "a declared-but-empty key in another vault must not block the real one"
        );

        // Two vaults that both merely DECLARE the same key still overlap —
        // just as a non-blocking signal, not a refusal.
        let overlap = find_declared_overlap(&c, a.id, Some(v2.id)).unwrap();
        assert_eq!(
            overlap.map(|o| o.key),
            Some("ANTHROPIC_API_KEY".to_string())
        );
    }

    /// Two vaults that both actually HOLD a value for the same key are a real
    /// conflict: the agent would run as whichever one happened to win. This is
    /// the one case [`find_ambiguity`] still blocks.
    #[test]
    fn two_stored_values_for_the_same_key_are_still_blocked() {
        let c = crate::db::open_memory().unwrap();
        let a = node("worker", NodeConfig::Agent(AgentConfig::default()));
        let v1 = vault("alice", &[]);
        let v2 = vault("bob", &[]);
        for n in [&a, &v1, &v2] {
            board::create(&c, n).unwrap();
        }
        board::add_wire(&c, a.id, v1.id, wheel_board::WireType::Read, None).unwrap();
        put(&c, &key(), v1.id, "ANTHROPIC_API_KEY", "sk-ant-api03-one").unwrap();
        put(&c, &key(), v2.id, "ANTHROPIC_API_KEY", "sk-ant-api03-two").unwrap();

        let clash = find_ambiguity(&c, a.id, Some(v2.id)).unwrap();
        assert_eq!(
            clash.map(|c| c.key),
            Some("ANTHROPIC_API_KEY".to_string()),
            "two REAL values for one key must still clash"
        );
    }

    /// 028 face 5, extended to the PUT path (PM ruling): a vault that only
    /// DECLARES a key must not block `PUT`ting the real value into another
    /// vault the same agent reads. `supplies_key` is what `store_in_vault`
    /// refuses on; it must agree with `find_ambiguity`'s stored-only basis.
    #[test]
    fn supplies_key_does_not_see_a_declared_but_empty_key() {
        let c = crate::db::open_memory().unwrap();
        let a = node("worker", NodeConfig::Agent(AgentConfig::default()));
        let declares_only = vault("alice", &["ANTHROPIC_API_KEY"]);
        let about_to_hold_it = vault("bob", &[]);
        for n in [&a, &declares_only, &about_to_hold_it] {
            board::create(&c, n).unwrap();
        }
        board::add_wire(
            &c,
            a.id,
            declares_only.id,
            wheel_board::WireType::Read,
            None,
        )
        .unwrap();
        board::add_wire(
            &c,
            a.id,
            about_to_hold_it.id,
            wheel_board::WireType::Read,
            None,
        )
        .unwrap();

        assert_eq!(
            supplies_key(&c, a.id, "ANTHROPIC_API_KEY", about_to_hold_it.id).unwrap(),
            None,
            "a bare declaration elsewhere must not block the PUT"
        );
    }

    /// The blocking half still works: a vault that already HOLDS the key is
    /// found and named, so the 409 in `store_in_vault_until` still fires on a
    /// real clash.
    #[test]
    fn supplies_key_still_finds_a_real_stored_value_elsewhere() {
        let c = crate::db::open_memory().unwrap();
        let a = node("worker", NodeConfig::Agent(AgentConfig::default()));
        let holds_it = vault("alice", &[]);
        let target = vault("bob", &[]);
        for n in [&a, &holds_it, &target] {
            board::create(&c, n).unwrap();
        }
        put(
            &c,
            &key(),
            holds_it.id,
            "ANTHROPIC_API_KEY",
            "sk-ant-api03-real",
        )
        .unwrap();
        board::add_wire(&c, a.id, holds_it.id, wheel_board::WireType::Read, None).unwrap();
        board::add_wire(&c, a.id, target.id, wheel_board::WireType::Read, None).unwrap();

        assert_eq!(
            supplies_key(&c, a.id, "ANTHROPIC_API_KEY", target.id).unwrap(),
            Some("alice".to_string())
        );
    }

    /// The non-blocking signal `store_in_vault_until` warns on: a bare
    /// declaration elsewhere is still worth surfacing, just never refusing.
    #[test]
    fn declares_key_finds_a_bare_declaration_for_the_warning() {
        let c = crate::db::open_memory().unwrap();
        let a = node("worker", NodeConfig::Agent(AgentConfig::default()));
        let declares_only = vault("alice", &["ANTHROPIC_API_KEY"]);
        let target = vault("bob", &[]);
        for n in [&a, &declares_only, &target] {
            board::create(&c, n).unwrap();
        }
        board::add_wire(
            &c,
            a.id,
            declares_only.id,
            wheel_board::WireType::Read,
            None,
        )
        .unwrap();
        board::add_wire(&c, a.id, target.id, wheel_board::WireType::Read, None).unwrap();

        assert_eq!(
            declares_key(&c, a.id, "ANTHROPIC_API_KEY", target.id).unwrap(),
            Some("alice".to_string())
        );
    }

    /// The UI can only warn "re-login by ..." if the expiry survives beside
    /// the value. It is stored on the row so the two cannot drift.
    #[test]
    fn an_expiry_round_trips_with_the_value_it_belongs_to() {
        let c = crate::db::open_memory().unwrap();
        let v = vault("creds", &[]);
        board::create(&c, &v).unwrap();

        let when = wheel_board::Timestamp::parse_rfc3339("2026-09-06T12:00:00Z").unwrap();
        put_with_expiry(
            &c,
            &key(),
            v.id,
            "CLAUDE_CODE_OAUTH_TOKEN",
            "tok",
            Some(when),
        )
        .unwrap();
        assert_eq!(
            expiry_of(&c, v.id, "CLAUDE_CODE_OAUTH_TOKEN").unwrap(),
            Some(when)
        );

        // Absent means durable OR unknown -- never "already expired".
        put(&c, &key(), v.id, "ANTHROPIC_API_KEY", "k").unwrap();
        assert_eq!(expiry_of(&c, v.id, "ANTHROPIC_API_KEY").unwrap(), None);

        // Overwriting without an expiry CLEARS it: the new value is a
        // different credential and must not inherit the old one's deadline.
        put(&c, &key(), v.id, "CLAUDE_CODE_OAUTH_TOKEN", "tok2").unwrap();
        assert_eq!(
            expiry_of(&c, v.id, "CLAUDE_CODE_OAUTH_TOKEN").unwrap(),
            None
        );
    }

    /// `GET auth` needs the vault name AND the deadline in one answer.
    #[test]
    fn credential_detail_names_the_vault_the_key_and_the_deadline() {
        let c = crate::db::open_memory().unwrap();
        let v = vault("anthropic-alice", &[]);
        let a = node("worker", NodeConfig::Agent(AgentConfig::default()));
        board::create(&c, &v).unwrap();
        board::create(&c, &a).unwrap();
        board::add_wire(&c, a.id, v.id, wheel_board::WireType::Read, None).unwrap();

        let when = wheel_board::Timestamp::parse_rfc3339("2026-09-06T12:00:00Z").unwrap();
        put_with_expiry(
            &c,
            &key(),
            v.id,
            "CLAUDE_CODE_OAUTH_TOKEN",
            "tok",
            Some(when),
        )
        .unwrap();

        let (name, k, exp) = credential_detail(&c, a.id, wheel_board::Harness::Claude)
            .unwrap()
            .unwrap();
        assert_eq!(name, "anthropic-alice");
        assert_eq!(k, "CLAUDE_CODE_OAUTH_TOKEN");
        assert_eq!(exp, Some(when));

        // A codex agent is not authenticated by an Anthropic credential.
        assert!(credential_detail(&c, a.id, wheel_board::Harness::Codex)
            .unwrap()
            .is_none());
    }

    /// ADVERSARY 021. The spawn gate reads the VAULT's expiry, per agent — so
    /// one expiring credential in a vault read by N agents stops all N at
    /// once, not just the one that authenticated. This pins the blast radius
    /// the refusal exists to prevent.
    #[test]
    fn one_expiry_on_a_shared_vault_reaches_every_reader() {
        let c = crate::db::open_memory().unwrap();
        let v = vault("team", &[]);
        board::create(&c, &v).unwrap();

        let agents: Vec<_> = ["alice", "bob", "carol"]
            .iter()
            .map(|n| {
                let a = node(n, NodeConfig::Agent(AgentConfig::default()));
                board::create(&c, &a).unwrap();
                board::add_wire(&c, a.id, v.id, wheel_board::WireType::Read, None).unwrap();
                a
            })
            .collect();

        let past = wheel_board::Timestamp::parse_rfc3339("2020-01-01T00:00:00Z").unwrap();
        put_with_expiry(
            &c,
            &key(),
            v.id,
            "CLAUDE_CODE_OAUTH_TOKEN",
            "tok",
            Some(past),
        )
        .unwrap();

        // Every reader sees the same lapsed credential, not just the one that
        // put it there.
        for a in &agents {
            let (name, _k, exp) = credential_detail(&c, a.id, wheel_board::Harness::Claude)
                .unwrap()
                .unwrap();
            assert_eq!(name, "team");
            assert_eq!(exp, Some(past), "{} must see the vault's expiry", a.name);
        }

        // ...and the readers are exactly who a refusal must name.
        let mut readers: Vec<String> = agents_reading(&c, v.id)
            .unwrap()
            .into_iter()
            .filter_map(|id| {
                board::get(&c, id)
                    .ok()
                    .flatten()
                    .map(|n| n.name.to_string())
            })
            .collect();
        readers.sort();
        assert_eq!(readers, ["alice", "bob", "carol"]);
    }

    /// If a child echoes a vaulted credential, it must not survive into a log
    /// line or a transcript that the operator or another agent can read.
    #[test]
    fn a_vaulted_credential_is_redacted_out_of_anything_a_child_echoes() {
        const SECRET: &str = "sk-ant-oat01-this-must-never-appear";
        let line = format!("running with token {SECRET} now");
        let cleaned = redact(&line, &[SECRET.to_string()]);
        assert!(!cleaned.contains(SECRET), "{cleaned}");
        assert!(cleaned.contains("running with token"), "{cleaned}");
    }

    #[test]
    fn a_value_round_trips_and_is_not_stored_in_the_clear() {
        let c = crate::db::open_memory().unwrap();
        let v = vault("creds", &[]);
        board::create(&c, &v).unwrap();
        let vk = key();

        put(&c, &vk, v.id, "ANTHROPIC_API_KEY", "sk-ant-api03-secret").unwrap();
        assert_eq!(
            get(&c, &vk, v.id, "ANTHROPIC_API_KEY").unwrap().as_deref(),
            Some("sk-ant-api03-secret")
        );

        let stored: Vec<u8> = c
            .query_row(
                "SELECT ciphertext FROM vault_values WHERE node_id = ?1",
                params![v.id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            !String::from_utf8_lossy(&stored).contains("sk-ant"),
            "the plaintext must not be recoverable from the row"
        );
    }

    /// A row moved to another key must fail to decrypt rather than quietly
    /// becoming that other secret -- which would silently swap one account's
    /// credential for another's.
    #[test]
    fn ciphertext_is_bound_to_its_vault_and_key() {
        let c = crate::db::open_memory().unwrap();
        let v = vault("creds", &[]);
        board::create(&c, &v).unwrap();
        let vk = key();
        put(&c, &vk, v.id, "A", "value-of-a").unwrap();

        c.execute(
            "UPDATE vault_values SET key = 'B' WHERE node_id = ?1 AND key = 'A'",
            params![v.id.to_string()],
        )
        .unwrap();
        assert!(
            get(&c, &vk, v.id, "B").is_err(),
            "a relabelled row must not decrypt as the new key"
        );
    }

    #[test]
    fn a_different_project_key_cannot_read_the_values() {
        let c = crate::db::open_memory().unwrap();
        let v = vault("creds", &[]);
        board::create(&c, &v).unwrap();
        put(&c, &key(), v.id, "K", "secret").unwrap();

        let other =
            VaultKey::from_base64(&base64::engine::general_purpose::STANDARD.encode([9u8; 32]))
                .unwrap();
        assert!(get(&c, &other, v.id, "K").is_err());
    }

    #[test]
    fn a_vault_key_must_be_thirty_two_bytes() {
        use base64::engine::general_purpose::STANDARD as B;
        assert!(VaultKey::from_base64(&B.encode([1u8; 16])).is_err());
        assert!(VaultKey::from_base64(&B.encode([1u8; 32])).is_ok());
        assert!(VaultKey::from_base64("not base64!!").is_err());
    }

    /// The rule PM set: two vaults offering the same credential is refused,
    /// never resolved, because resolving it means choosing an account for the
    /// user and being silent about it. "Offering" means a STORED value (028
    /// face 5) — a declaration alone does not compete.
    #[test]
    fn two_vaults_offering_the_same_credential_are_ambiguous() {
        let c = crate::db::open_memory().unwrap();
        let a = node("worker", NodeConfig::Agent(AgentConfig::default()));
        let personal = vault("personal", &["ANTHROPIC_API_KEY"]);
        let work = vault("work", &["ANTHROPIC_API_KEY"]);
        for n in [&a, &personal, &work] {
            board::create(&c, n).unwrap();
        }
        put(
            &c,
            &key(),
            personal.id,
            "ANTHROPIC_API_KEY",
            "sk-ant-api03-personal",
        )
        .unwrap();
        put(
            &c,
            &key(),
            work.id,
            "ANTHROPIC_API_KEY",
            "sk-ant-api03-work",
        )
        .unwrap();

        // One vault: fine.
        board::add_wire(&c, a.id, personal.id, WireType::Read, None).unwrap();
        assert!(find_ambiguity(&c, a.id, None).unwrap().is_none());

        // The second is refused at creation, naming both vaults and the key.
        let err = board::add_wire(&c, a.id, work.id, WireType::Read, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("ambiguous credential"), "{err}");
        assert!(err.contains("ANTHROPIC_API_KEY"), "{err}");
        assert!(err.contains("personal") && err.contains("work"), "{err}");
    }

    /// Different accounts of the same provider is the POINT, so two vaults
    /// holding different keys must be allowed.
    #[test]
    fn two_vaults_with_different_keys_are_fine() {
        let c = crate::db::open_memory().unwrap();
        let a = node("worker", NodeConfig::Agent(AgentConfig::default()));
        let anthropic = vault("anthropic", &["ANTHROPIC_API_KEY"]);
        let openai = vault("openai", &["CODEX_API_KEY"]);
        for n in [&a, &anthropic, &openai] {
            board::create(&c, n).unwrap();
        }
        board::add_wire(&c, a.id, anthropic.id, WireType::Read, None).unwrap();
        board::add_wire(&c, a.id, openai.id, WireType::Read, None).unwrap();
        assert!(find_ambiguity(&c, a.id, None).unwrap().is_none());
    }

    /// Two agents may each have their OWN account. The ambiguity is per agent,
    /// not per board -- otherwise the multi-account feature would forbid
    /// itself.
    #[test]
    fn two_agents_may_use_different_vaults_for_the_same_key() {
        let c = crate::db::open_memory().unwrap();
        let one = node("one", NodeConfig::Agent(AgentConfig::default()));
        let two = node("two", NodeConfig::Agent(AgentConfig::default()));
        let personal = vault("personal", &["ANTHROPIC_API_KEY"]);
        let work = vault("work", &["ANTHROPIC_API_KEY"]);
        for n in [&one, &two, &personal, &work] {
            board::create(&c, n).unwrap();
        }
        board::add_wire(&c, one.id, personal.id, WireType::Read, None).unwrap();
        board::add_wire(&c, two.id, work.id, WireType::Read, None).unwrap();
        assert!(find_ambiguity(&c, one.id, None).unwrap().is_none());
        assert!(find_ambiguity(&c, two.id, None).unwrap().is_none());
    }

    /// The spawn-time check is the last line: a board can reach an ambiguous
    /// state without passing the other two (an import, or wires written before
    /// the rule existed), and starting anyway would pick an account silently.
    #[test]
    fn env_for_agent_refuses_rather_than_choosing_a_winner() {
        let c = crate::db::open_memory().unwrap();
        let a = node("worker", NodeConfig::Agent(AgentConfig::default()));
        let one = vault("one", &["ANTHROPIC_API_KEY"]);
        let two = vault("two", &["ANTHROPIC_API_KEY"]);
        for n in [&a, &one, &two] {
            board::create(&c, n).unwrap();
        }
        put(&c, &key(), one.id, "ANTHROPIC_API_KEY", "sk-ant-api03-one").unwrap();
        put(&c, &key(), two.id, "ANTHROPIC_API_KEY", "sk-ant-api03-two").unwrap();
        // Straight into the table, bypassing add_wire's check exactly as a
        // restored export would.
        for v in [&one, &two] {
            c.execute(
                "INSERT INTO wires (from_id,to_id,type,granted_by,created_at)
                 VALUES (?1,?2,'read',NULL,?3)",
                params![
                    a.id.to_string(),
                    v.id.to_string(),
                    wheel_board::Timestamp::now().to_string()
                ],
            )
            .unwrap();
        }
        let err = env_for_agent(&c, &key(), a.id).unwrap_err().to_string();
        assert!(err.contains("ambiguous credential"), "{err}");
    }

    #[test]
    fn only_wired_vaults_reach_an_agent() {
        let c = crate::db::open_memory().unwrap();
        let a = node("worker", NodeConfig::Agent(AgentConfig::default()));
        let mine = vault("mine", &[]);
        let theirs = vault("theirs", &[]);
        for n in [&a, &mine, &theirs] {
            board::create(&c, n).unwrap();
        }
        board::add_wire(&c, a.id, mine.id, WireType::Read, None).unwrap();
        let vk = key();
        put(&c, &vk, mine.id, "MINE", "m").unwrap();
        put(&c, &vk, theirs.id, "THEIRS", "t").unwrap();

        let env = env_for_agent(&c, &vk, a.id).unwrap();
        assert_eq!(env, vec![("MINE".to_string(), "m".to_string())]);
    }

    fn session(access: &str, refresh: &str) -> crate::auth::OauthSession {
        crate::auth::OauthSession::for_tests(
            access,
            refresh,
            4_102_444_800_000,
            &["user:inference"],
            Some("acct-A"),
        )
    }

    fn put_session(c: &Connection, vault: Uuid, s: &crate::auth::OauthSession) {
        put(
            c,
            &key(),
            vault,
            wheel_board::CLAUDE_OAUTH_SESSION,
            &s.to_vault_value(),
        )
        .unwrap();
    }

    /// A child gets the access token and nothing else. The refresh token in
    /// a child is a second refresher of a single-use token, and a place it
    /// can be stolen from.
    #[test]
    fn a_vaulted_login_reaches_a_child_as_its_access_token_only() {
        let c = crate::db::open_memory().unwrap();
        let v = vault("creds", &[]);
        let a = node("worker", NodeConfig::Agent(AgentConfig::default()));
        board::create(&c, &v).unwrap();
        board::create(&c, &a).unwrap();
        board::add_wire(&c, a.id, v.id, WireType::Read, None).unwrap();
        put_session(
            &c,
            v.id,
            &session("sk-ant-oat01-access", "sk-ant-ort01-refresh"),
        );

        let env = env_for_agent(&c, &key(), a.id).unwrap();
        assert_eq!(
            env,
            vec![(
                "CLAUDE_CODE_OAUTH_TOKEN".to_string(),
                "sk-ant-oat01-access".to_string()
            )]
        );
        assert!(
            !env.iter()
                .any(|(k, v)| v.contains("sk-ant-ort") || k == wheel_board::CLAUDE_OAUTH_SESSION),
            "the refresh token must never be exported: {env:?}"
        );
        assert_eq!(session_vault_for(&c, a.id).unwrap(), Some(v.id));
        assert_eq!(session_vaults(&c).unwrap(), vec![v.id]);
    }

    /// QA, tracing the refresh.rs test hangs to their root cause: `env_for_spawn` is the function
    /// every REAL spawn actually calls (`supervisor/mod.rs`'s `self.vault_key` branch), and it
    /// shipped without `env_for_agent`'s OAuth-session unpacking -- a vault-stored login reached the
    /// child as a raw `CLAUDE_OAUTH_SESSION` env var (the whole session JSON, refresh token
    /// included) instead of the access token under `CLAUDE_CODE_OAUTH_TOKEN`. The harness found no
    /// usable token, reported "please run /login", and the engine correctly (but permanently, since
    /// nothing was ever actually wrong with the login) parked the agent on `NeedsAuth`.
    ///
    /// Same property as `a_vaulted_login_reaches_a_child_as_its_access_token_only`, on the function
    /// that actually ships to a real child. Mutation-checked: reverting `env_for_spawn` to push
    /// `(key, v)` directly (its shape before this fix) makes this fail with the raw session JSON
    /// under the literal key `CLAUDE_OAUTH_SESSION` instead of the token under
    /// `CLAUDE_CODE_OAUTH_TOKEN`.
    #[test]
    fn a_real_spawns_env_unpacks_the_oauth_session_too() {
        let c = crate::db::open_memory().unwrap();
        let v = vault("creds", &[]);
        let a = node("worker", NodeConfig::Agent(AgentConfig::default()));
        board::create(&c, &v).unwrap();
        board::create(&c, &a).unwrap();
        board::add_wire(&c, a.id, v.id, WireType::Read, None).unwrap();
        put_session(
            &c,
            v.id,
            &session("sk-ant-oat01-access", "sk-ant-ort01-refresh"),
        );

        let env = env_for_spawn(&c, &key(), a.id, None, false).unwrap();
        assert_eq!(
            env,
            vec![(
                "CLAUDE_CODE_OAUTH_TOKEN".to_string(),
                "sk-ant-oat01-access".to_string()
            )],
            "a real spawn must see the unpacked access token, not the raw session: {env:?}"
        );
        assert!(
            !env.iter()
                .any(|(k, v)| v.contains("sk-ant-ort") || k == wheel_board::CLAUDE_OAUTH_SESSION),
            "the refresh token must never be exported: {env:?}"
        );
    }

    /// The login and a bare token are the same variable in the child, so two
    /// vaults supplying one each is the same coin-flip the ambiguity rule
    /// exists to refuse.
    #[test]
    fn a_vaulted_login_and_a_bare_token_elsewhere_are_ambiguous() {
        let c = crate::db::open_memory().unwrap();
        let a = node("worker", NodeConfig::Agent(AgentConfig::default()));
        let login = vault("login", &[]);
        let bare = vault("bare", &[]);
        for n in [&a, &login, &bare] {
            board::create(&c, n).unwrap();
        }
        put_session(&c, login.id, &session("sk-ant-oat01-a", "sk-ant-ort01-a"));
        put(
            &c,
            &key(),
            bare.id,
            "CLAUDE_CODE_OAUTH_TOKEN",
            "sk-ant-oat01-b",
        )
        .unwrap();
        board::add_wire(&c, a.id, login.id, WireType::Read, None).unwrap();

        let clash = find_ambiguity(&c, a.id, Some(bare.id)).unwrap();
        assert_eq!(
            clash.map(|x| x.key),
            Some("CLAUDE_CODE_OAUTH_TOKEN".to_string())
        );
        assert_eq!(
            supplies_key(&c, a.id, "CLAUDE_CODE_OAUTH_TOKEN", bare.id).unwrap(),
            Some("login".to_string())
        );
    }

    /// ADVERSARY TH4: a renewal that finishes after the operator signed in
    /// again must not put back the login they replaced.
    #[test]
    fn a_renewal_writes_only_over_the_login_it_renewed() {
        let c = crate::db::open_memory().unwrap();
        let v = vault("creds", &[]);
        board::create(&c, &v).unwrap();
        put_session(&c, v.id, &session("sk-ant-oat01-1", "sk-ant-ort01-1"));

        let renewed = session("sk-ant-oat01-2", "sk-ant-ort01-2");
        assert!(replace_session_if(&c, &key(), v.id, "sk-ant-ort01-1", &renewed).unwrap());
        assert_eq!(get_session(&c, &key(), v.id).unwrap().unwrap(), renewed);

        // The operator signs in again mid-renewal...
        let operators = session("sk-ant-oat01-op", "sk-ant-ort01-op");
        put_session(&c, v.id, &operators);
        // ...and the renewal of the login they replaced lands afterwards.
        let late = session("sk-ant-oat01-3", "sk-ant-ort01-3");
        assert!(!replace_session_if(&c, &key(), v.id, "sk-ant-ort01-2", &late).unwrap());
        assert_eq!(get_session(&c, &key(), v.id).unwrap().unwrap(), operators);
    }

    #[test]
    fn redaction_replaces_secrets_but_leaves_short_strings_alone() {
        let secrets = vec!["sk-ant-api03-longenough".to_string(), "ab".to_string()];
        let out = redact("token is sk-ant-api03-longenough ok", &secrets);
        assert!(!out.contains("sk-ant-api03-longenough"));
        assert!(out.contains("«redacted»"));
        // A two-character "secret" would turn ordinary prose into confetti.
        assert_eq!(redact("a cab in ab", &secrets), "a cab in ab");
    }
}
