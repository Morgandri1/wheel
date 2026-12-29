// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Board storage: nodes and wires.
//!
//! Every mutation validates through `wheel-core` — the same functions the API
//! calls — so the two cannot disagree about what a legal board is.

use anyhow::Result;

use super::tables;
use rusqlite::{params, Connection, OptionalExtension};
use uuid::Uuid;
use wheel_board::{
    check_expose, check_wire, AgentState, EndpointAuth, Node, NodeConfig, NodeName, NodeType,
    Position, Timestamp, Wire, WireType,
};

#[derive(Debug, thiserror::Error)]
pub enum BoardError {
    /// No engine registers extension node kinds yet, so none may be wired or created.
    #[error("extension node kind {0} is not registered on this engine")]
    UnregisteredKind(String),
    /// Two vaults an agent can read supply the same key. Refused rather than
    /// resolved: choosing one silently bills a real person's account.
    #[error("{0}")]
    Ambiguous(String),
    #[error("no such node: {0}")]
    NotFound(String),
    #[error("a node named {0:?} already exists")]
    NameTaken(String),
    #[error(transparent)]
    Wire(#[from] wheel_board::WireError),
    #[error(transparent)]
    Config(#[from] wheel_board::ConfigError),
    /// A table node's storage could not follow it. Its own message says why.
    #[error("{0}")]
    Storage(String),
    /// An agent's `fallback_vault` does not name a vault it reads.
    #[error("{0}")]
    Fallback(String),
    /// Two endpoint nodes answering the same `(method, path)`.
    /// `validate_endpoint_path`'s own doc comment claims paths "must be
    /// unambiguous", but nothing enforced it -- ingress's `match_endpoint`
    /// silently returns whichever one it finds first, so a second endpoint
    /// at the same path does not fail loudly, it shadows the first one
    /// (ADVERSARY, investigating the live Bearer-auth incident).
    #[error("{0}")]
    DuplicatePath(String),
}

fn row_to_node(row: &rusqlite::Row<'_>) -> rusqlite::Result<Node> {
    let id: String = row.get("id")?;
    let name: String = row.get("name")?;
    let ty: String = row.get("type")?;
    let config: String = row.get("config")?;

    // `type` and `config` are stored in separate columns but are one value in
    // the domain, so they are rejoined through the canonical adjacently-tagged
    // representation rather than matched on by hand here.
    let tagged = serde_json::json!({ "type": ty, "config": serde_json::from_str::<serde_json::Value>(&config).unwrap_or(serde_json::Value::Null) });
    let config: NodeConfig = serde_json::from_value(tagged).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })?;

    Ok(Node {
        id: id.parse().map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })?,
        name: NodeName::new(name).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })?,
        position: Position::new(row.get("x")?, row.get("y")?),
        wires: Vec::new(),
        config,
    })
}

/// Split a `NodeConfig` back into the `(type, config-json)` pair the schema
/// stores.
fn split_config(config: &NodeConfig) -> (String, String) {
    let v = serde_json::to_value(config).expect("a node config always serializes");
    let ty = v["type"].as_str().unwrap_or_default().to_string();
    let cfg = v
        .get("config")
        .cloned()
        .unwrap_or(serde_json::Value::Object(Default::default()));
    (ty, cfg.to_string())
}

pub fn create(conn: &Connection, node: &Node) -> Result<(), BoardError> {
    create_with(conn, node, &[])
}

/// As [`create`], honouring the engine's SSRF allowlist for `tool` nodes.
///
/// Empty in production, where the engine refuses to boot with one set, so this
/// is the same function with the same answers there (ADVERSARY 027).
pub fn create_with(
    conn: &Connection,
    node: &Node,
    allow_hosts: &[String],
) -> Result<(), BoardError> {
    wheel_board::validate_config_with(&node.config, allow_hosts)?;
    check_endpoint_path_unique(conn, node)?;
    // A node being created has no wires yet, so a fallback set here is always
    // refused: wire the vault first, then set it.
    check_fallback_vault(conn, node)?;
    let (ty, cfg) = split_config(&node.config);
    let now = Timestamp::now().to_rfc3339();

    conn.execute(
        "INSERT INTO nodes (id,name,type,config,x,y,created_at,updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?7)",
        params![
            node.id.to_string(),
            node.name.as_str(),
            ty,
            cfg,
            node.position.x,
            node.position.y,
            now
        ],
    )
    .map_err(|e| match e {
        rusqlite::Error::SqliteFailure(f, _)
            if f.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            BoardError::NameTaken(node.name.to_string())
        }
        other => BoardError::NotFound(other.to_string()),
    })?;

    if node.node_type() == NodeType::Agent {
        conn.execute(
            "INSERT INTO agent_state (node_id,status) VALUES (?1,'stopped')",
            params![node.id.to_string()],
        )
        .ok();
    }
    // A table node IS its table. Doing this here rather than in the route
    // means no caller can create one without its storage -- and a name that
    // cannot become a sqlite identifier fails the whole creation instead of
    // leaving a node on the board that silently has nowhere to put rows.
    if let NodeConfig::Table(cfg) = &node.config {
        // The name rule for table nodes is stricter than for other node types
        // (PM ruling): it becomes a sqlite identifier, so it must already be
        // one. Checked here, before the DDL, so the message names the rule
        // rather than reporting a SQL syntax error.
        if let Err(e) = wheel_board::validate_table_name(node.name.as_str()) {
            conn.execute(
                "DELETE FROM nodes WHERE id = ?1",
                params![node.id.to_string()],
            )
            .ok();
            return Err(BoardError::Storage(e.to_string()));
        }
        if let Err(e) = tables::create(conn, &node.name, cfg) {
            conn.execute(
                "DELETE FROM nodes WHERE id = ?1",
                params![node.id.to_string()],
            )
            .ok();
            return Err(BoardError::Storage(e.to_string()));
        }
    }
    Ok(())
}

/// Make every table node's sqlite table exist, at boot and after a reconcile.
///
/// `tables::create` ran from exactly one place -- node creation -- so a
/// project whose NODES survived while its db file was recreated, migrated or
/// restored kept the nodes and lost the tables: the board shows a table node
/// and every read of it answers "no such table". Nothing re-established them,
/// because creating a table was treated as part of creating a node rather
/// than as a property of the board that has to hold on every boot.
///
/// [`tables::ensure`], not [`tables::create`]: create REPLACES what is at the
/// name, which is right for a node that has just been made and would wipe
/// every table on the board if it ran here.
///
/// One table's failure is logged and does not stop the engine. A board with
/// nine good tables and one bad name is still a working board, and refusing
/// to boot would take the other nine down with it.
/// Add a completed turn and its cost to an agent's running totals.
///
/// Called with DELTAS. The harness reports both figures cumulatively for a
/// session, so the supervisor keeps the per-session baseline and hands the
/// difference here — otherwise a board's `turns` would be the sum of a
/// triangular series rather than a count.
pub fn add_spend(conn: &Connection, agent: Uuid, turns: u64, usd: f64) -> Result<()> {
    if turns == 0 && usd == 0.0 {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO agent_state (node_id, status, turns, usd)
              VALUES (?1, 'running', ?2, ?3)
         ON CONFLICT(node_id) DO UPDATE
            SET turns = turns + ?2,
                usd   = usd + ?3",
        rusqlite::params![agent.to_string(), turns as i64, usd],
    )?;
    Ok(())
}

/// Has this agent spent past its configured ceiling?
///
/// Returns the reason to show the operator, or `None`. Read after every
/// recorded turn: §3e's `budget` existed as a config field that nothing
/// consulted, so an agent in a loop burned tokens with nothing to stop it —
/// which is the same root as the discarded usage events, since a budget cannot
/// be enforced against a total nobody counts.
pub fn budget_exceeded(conn: &Connection, agent: Uuid) -> Result<Option<String>> {
    let Some(node) = get(conn, agent)? else {
        return Ok(None);
    };
    let Some(cfg) = node.config.as_agent() else {
        return Ok(None);
    };
    let Some(budget) = cfg.budget else {
        return Ok(None);
    };
    let spend = agent_state(conn, agent)
        .unwrap_or_default()
        .spend
        .unwrap_or_default();

    if let Some(max) = budget.max_turns {
        if spend.turns >= max {
            return Ok(Some(format!(
                "budget reached: {} turns of the {max} allowed. The agent is stopped; \
                 raise `budget.max_turns` or clear it to continue.",
                spend.turns
            )));
        }
    }
    if let Some(max) = budget.max_usd {
        if spend.usd >= max {
            return Ok(Some(format!(
                "budget reached: ${:.4} of the ${max:.4} allowed. The agent is stopped; \
                 raise `budget.max_usd` or clear it to continue.",
                spend.usd
            )));
        }
    }
    Ok(None)
}

pub fn ensure_tables(conn: &Connection) -> Result<()> {
    // Deliberately NOT `list(conn)?`. This runs on the boot path, and `list`
    // fails WHOLE rather than per row: one node whose `id` is not a uuid — a
    // hand-seeded fixture, a partial restore, a row written by a tool that did
    // not know better — makes it return Err, which aborted the engine's boot
    // with a rusqlite conversion error naming neither the row nor the column.
    // An engine that refuses to start because of one malformed row is a far
    // worse failure than the row.
    //
    // This pass is a best-effort repair, so it reads only what it needs (table
    // nodes' names and configs, never their ids) and skips what it cannot
    // parse, loudly. A skipped node keeps its storage un-ensured; it does not
    // take the project down with it.
    let mut stmt = conn.prepare("SELECT name, config FROM nodes WHERE type = 'table'")?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get::<_, String>("name")?, r.get::<_, String>("config")?))
    })?;

    for row in rows {
        let (name, config) = match row {
            Ok(v) => v,
            Err(e) => {
                tracing::error!(error = %e, "unreadable node row; skipping it rather than refusing to boot");
                continue;
            }
        };
        let Ok(parsed) = name.parse::<wheel_board::NodeName>() else {
            tracing::error!(name = %name, "table node has an unusable name; skipping its storage");
            continue;
        };
        let cfg: wheel_board::TableConfig = match serde_json::from_str(&config) {
            Ok(c) => c,
            Err(e) => {
                tracing::error!(node = %parsed, error = %e, "table node has an unreadable config; skipping its storage");
                continue;
            }
        };
        if let Err(e) = tables::ensure(conn, &parsed, &cfg) {
            tracing::error!(node = %parsed, error = %e, "could not restore this table node's storage");
        }
    }
    Ok(())
}

pub fn get(conn: &Connection, id: Uuid) -> Result<Option<Node>> {
    let mut node = conn
        .prepare("SELECT * FROM nodes WHERE id = ?1")?
        .query_row(params![id.to_string()], row_to_node)
        .optional()?;
    if let Some(n) = node.as_mut() {
        n.wires = wires_from(conn, id)?;
    }
    Ok(node)
}

pub fn get_by_name(conn: &Connection, name: &str) -> Result<Option<Node>> {
    let mut node = conn
        .prepare("SELECT * FROM nodes WHERE name = ?1")?
        .query_row(params![name], row_to_node)
        .optional()?;
    if let Some(n) = node.as_mut() {
        n.wires = wires_from(conn, n.id)?;
    }
    Ok(node)
}

/// Every node on the board, each with its outgoing wires attached.
pub fn list(conn: &Connection) -> Result<Vec<Node>> {
    let mut stmt = conn.prepare("SELECT * FROM nodes ORDER BY name")?;
    // Per row, not whole (BUG-031). `collect::<Result<_, _>>()` gave up the
    // entire board on the first row it could not read, so a single node whose
    // `id` is not a uuid turned `GET /v1/board` into a 500 and made every OTHER
    // node unreachable — the operator loses the board, and the board is the
    // thing that would have shown them which node was wrong.
    //
    // Skipping the unreadable row is not a silent loss: it is logged with the
    // id as stored, which is the only handle anyone has for repairing it. One
    // node missing and named beats every node missing and unexplained.
    let mut unreadable = 0usize;
    let mut nodes: Vec<Node> = Vec::new();
    for row in stmt.query_map([], |r| {
        let id: String = r.get("id").unwrap_or_default();
        Ok((id, row_to_node(r)))
    })? {
        let Ok((stored_id, parsed)) = row else {
            unreadable += 1;
            continue;
        };
        match parsed {
            Ok(n) => nodes.push(n),
            Err(e) => {
                unreadable += 1;
                tracing::error!(
                    stored_id = %stored_id,
                    error = %e,
                    "this node row cannot be read and is being left off the board; every other \
                     node is still served"
                );
            }
        }
    }
    if unreadable > 0 {
        tracing::error!(
            unreadable,
            "the board is being served WITHOUT rows that could not be read"
        );
    }
    for n in &mut nodes {
        n.wires = wires_from(conn, n.id)?;
    }
    Ok(nodes)
}

pub fn wires_from(conn: &Connection, from: Uuid) -> Result<Vec<Wire>> {
    let mut stmt = conn
        .prepare("SELECT to_id, type, expose FROM wires WHERE from_id = ?1 ORDER BY to_id, type")?;
    let rows = stmt.query_map(params![from.to_string()], |r| {
        let to: String = r.get(0)?;
        let ty: String = r.get(1)?;
        let expose: bool = r.get(2)?;
        Ok((to, ty, expose))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (to, ty, expose) = row?;
        let mut wire = Wire::new(
            to.parse()?,
            serde_json::from_value(serde_json::Value::String(ty))?,
        );
        wire.expose = expose;
        out.push(wire);
    }
    Ok(out)
}

/// Why an [`ExposeEvent`] happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ExposeReason {
    /// Someone set or cleared it.
    Changed,
    /// The upgrade that introduced `expose` turned it on.
    Migrated,
    /// An exposed wire was removed, itself or with one of its nodes.
    Removed,
}

/// The actor of a removal by a node delete whose caller named nobody.
const CASCADE: &str = "system:cascade";
/// The actor of a wire removal whose caller named nobody.
const UNATTRIBUTED: &str = "system:unattributed";

/// One change of a wire's `expose`, kept for the audit.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ExposeEvent {
    /// Only ever grows, so a reader keeps the last one it saw as its cursor.
    pub id: i64,
    pub from: Uuid,
    pub to: Uuid,
    pub expose: bool,
    pub reason: ExposeReason,
    /// Who did it, as the caller named them; `system:migrate` for the upgrade.
    pub actor: String,
    pub tier: Option<String>,
    pub at: Timestamp,
}

/// A page of the audit, with where the log stands.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ExposeEvents {
    pub events: Vec<ExposeEvent>,
    /// The highest id ever assigned, 0 if none was. Lower than a reader's
    /// cursor means the database was restored from before it.
    pub last_id: i64,
}

/// The events after `id` (0 for all), oldest first.
pub fn expose_events_since(conn: &Connection, id: i64) -> Result<ExposeEvents> {
    // Read first and bounding the rows, so the two cannot disagree.
    let last_id: i64 = conn.query_row(
        "SELECT coalesce(max(seq), 0) FROM sqlite_sequence WHERE name = 'expose_events'",
        [],
        |r| r.get(0),
    )?;
    let mut stmt = conn.prepare(
        "SELECT id, from_id, to_id, expose, reason, at, actor, tier FROM expose_events
         WHERE id > ?1 AND id <= ?2 ORDER BY id",
    )?;
    let rows = stmt.query_map(params![id, last_id], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, bool>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, String>(6)?,
            r.get::<_, Option<String>>(7)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, from, to, expose, reason, at, actor, tier) = row?;
        out.push(ExposeEvent {
            id,
            from: from.parse()?,
            to: to.parse()?,
            expose,
            reason: match reason.as_str() {
                "migrated" => ExposeReason::Migrated,
                "removed" => ExposeReason::Removed,
                _ => ExposeReason::Changed,
            },
            actor,
            tier,
            at: Timestamp::parse_rfc3339(&at)?,
        });
    }
    Ok(ExposeEvents {
        events: out,
        last_id,
    })
}

/// The `(from, to)` of wires the upgrade exposed that are still exposed, for
/// the board's notice. One since removed or unexposed is left out.
pub fn exposed_by_upgrade(conn: &Connection) -> Result<Vec<(Uuid, Uuid)>> {
    let mut stmt = conn.prepare(
        "SELECT m.from_id, m.to_id FROM expose_events m
         JOIN wires w ON w.from_id = m.from_id AND w.to_id = m.to_id
         WHERE m.reason = 'migrated' AND w.type = 'read' AND w.expose = 1
         ORDER BY m.from_id, m.to_id",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    let mut out = Vec::new();
    for row in rows {
        let (from, to) = row?;
        out.push((from.parse()?, to.parse()?));
    }
    Ok(out)
}

/// Wires pointing AT a node — needed for the preamble's "both directions" view
/// and for ctx injection lookup.
pub fn wires_to(conn: &Connection, to: Uuid) -> Result<Vec<(Uuid, WireType)>> {
    let mut stmt =
        conn.prepare("SELECT from_id, type FROM wires WHERE to_id = ?1 ORDER BY from_id, type")?;
    let rows = stmt.query_map(params![to.to_string()], |r| {
        let from: String = r.get(0)?;
        let ty: String = r.get(1)?;
        Ok((from, ty))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (from, ty) = row?;
        out.push((
            from.parse()?,
            serde_json::from_value(serde_json::Value::String(ty))?,
        ));
    }
    Ok(out)
}

pub fn delete(conn: &Connection, id: Uuid) -> Result<bool> {
    delete_by(conn, id, CASCADE, None)
}

/// [`delete`], naming who did it in the [`ExposeEvent`] of each exposed wire
/// the node takes with it.
pub fn delete_by(conn: &Connection, id: Uuid, actor: &str, tier: Option<&str>) -> Result<bool> {
    // The user's rows are not covered by the schema's cascades: `t_<name>` is
    // a table of its own, so deleting the node has to take it too or the data
    // outlives the thing that addressed it.
    if let Some(node) = get(conn, id)? {
        if let NodeConfig::Table(_) = &node.config {
            // Not `.ok()`. A drop that fails and is ignored deletes the node
            // row anyway, and the tenant's rows outlive the only thing that
            // addressed them -- invisible on the board, and waiting under a
            // name someone can create again. Failing the delete leaves a node
            // the operator can retry; succeeding quietly does not.
            tables::drop(conn, &node.name)?;
        }
    }
    // Wires, agent_state, messages, tokens and logs all cascade via the schema.
    let id = id.to_string();
    let n = atomically(conn, || {
        // Before the cascade, which leaves nothing to say they were exposed.
        conn.execute(
            "INSERT INTO expose_events (from_id,to_id,expose,reason,actor,tier,at)
             SELECT from_id, to_id, 0, 'removed', ?2, ?3, ?4 FROM wires
             WHERE expose = 1 AND (from_id = ?1 OR to_id = ?1)
             ORDER BY from_id, to_id",
            params![id, actor, tier, Timestamp::now().to_rfc3339()],
        )?;
        conn.execute("DELETE FROM nodes WHERE id = ?1", params![id])
    })?;
    Ok(n > 0)
}

/// The name of a `ctx` node `agent` already holds a `write` wire to, if any.
/// Finding 043's addendum only checks ONE additional hop past the direct
/// endpoint->agent leg (explicitly not general graph reachability), so this
/// stops at the first ctx write wire found rather than collecting all of them.
fn agent_ctx_write_target(conn: &Connection, agent: Uuid) -> Result<Option<String>> {
    for wire in wires_from(conn, agent)? {
        if wire.wire_type == WireType::Write {
            if let Some(node) = get(conn, wire.to)? {
                if node.node_type() == NodeType::Ctx {
                    return Ok(Some(node.name.to_string()));
                }
            }
        }
    }
    Ok(None)
}

/// Whether `agent` already receives a `send` wire from an `auth:none`
/// endpoint, and that endpoint's id if so.
fn unauthenticated_endpoint_sending_to(conn: &Connection, agent: Uuid) -> Result<Option<Uuid>> {
    for (from, ty) in wires_to(conn, agent)? {
        if ty == WireType::Send {
            if let Some(node) = get(conn, from)? {
                if matches!(&node.config, NodeConfig::Endpoint(cfg) if cfg.auth == EndpointAuth::None)
                {
                    return Ok(Some(from));
                }
            }
        }
    }
    Ok(None)
}

/// Finding 043 (+ its 2026-09-13 addendum): warn when a wire creates, or
/// completes, the dangerous combination `endpoint(auth:none) --send--> agent
/// --write--> ctx`. The two legs can be drawn in either order, so this is
/// checked from whichever side the NEW wire is on:
///
/// - the new wire IS the endpoint->agent leg: warn the plain form always (an
///   unauthenticated endpoint reaching a capable agent is dangerous even with
///   no ctx write), and the worse, distinct form if the agent already writes
///   a ctx (043's addendum: that reinjects into every OTHER agent reading it,
///   on every start/context-clear -- board-wide and durable, not one turn).
/// - the new wire IS the agent->ctx write leg, and the agent already has an
///   `auth:none` endpoint sending to it: the combination is only COMPLETED
///   now, by this wire, so it gets the same distinct warning.
///
/// Deliberately one hop, not graph reachability (the addendum is explicit
/// about that scope), and deliberately non-fatal on any lookup error (a
/// warning that fails to compute must never block a wire the §3 matrix
/// otherwise allows) -- callers use `.ok().flatten()`, matching the existing
/// vault-overlap warning below.
fn endpoint_agent_ctx_warning(
    conn: &Connection,
    from_node: &Node,
    to: Uuid,
    to_node: &Node,
    ty: WireType,
) -> Result<Option<String>> {
    if from_node.node_type() == NodeType::Endpoint
        && to_node.node_type() == NodeType::Agent
        && ty == WireType::Send
    {
        let unauthenticated = matches!(&from_node.config, NodeConfig::Endpoint(cfg) if cfg.auth == EndpointAuth::None);
        if !unauthenticated {
            return Ok(None);
        }
        return Ok(Some(match agent_ctx_write_target(conn, to)? {
            Some(ctx_name) => format!(
                "finding 043 addendum: this exposes ctx {ctx_name} to unauthenticated internet \
                 content via agent {} — reinjected into the system prompt of every OTHER agent \
                 that reads {ctx_name}, on every start or context-clear, not scoped to one turn",
                to_node.name
            ),
            None => format!(
                "finding 043: this exposes agent {} to unauthenticated input from anyone who \
                 can reach the endpoint's public URL",
                to_node.name
            ),
        }));
    }

    if from_node.node_type() == NodeType::Agent
        && to_node.node_type() == NodeType::Ctx
        && ty == WireType::Write
    {
        if unauthenticated_endpoint_sending_to(conn, from_node.id)?.is_some() {
            return Ok(Some(format!(
                "finding 043 addendum: agent {} already receives unauthenticated internet \
                 content from an endpoint with no auth — with this wire, that content is \
                 reinjected into the system prompt of every OTHER agent that reads {}, on every \
                 start or context-clear, not scoped to one turn",
                from_node.name, to_node.name
            )));
        }
        return Ok(None);
    }

    Ok(None)
}

/// Create a wire after checking it against the §3 matrix.
///
/// `Ok(Some(warning))` is a wire that was created but deserves the operator's
/// attention (028 face 5: two vaults declaring the same credential; finding
/// 043 and its addendum: an unauthenticated endpoint reaching, directly or
/// via one more ctx-write hop, a capable agent); it is not an error and must
/// not be treated as one.
///
/// This is the only way a wire is made, granted ones included, and it takes no
/// `expose`: a new wire never exposes, and an existing one is left as it is.
/// Only [`set_wire_expose`] changes that.
pub fn add_wire(
    conn: &Connection,
    from: Uuid,
    to: Uuid,
    ty: WireType,
    granted_by: Option<Uuid>,
) -> Result<Option<String>, BoardError> {
    let from_node = get(conn, from)
        .ok()
        .flatten()
        .ok_or_else(|| BoardError::NotFound(from.to_string()))?;
    let to_node = get(conn, to)
        .ok()
        .flatten()
        .ok_or_else(|| BoardError::NotFound(to.to_string()))?;

    check_wire(from, from_node.node_type(), to, to_node.node_type(), ty)?;
    if let NodeConfig::Extension(c) = &from_node.config {
        return Err(BoardError::UnregisteredKind(format!(
            "{}/{}",
            c.extension, c.kind
        )));
    }

    let is_vault_read = from_node.node_type() == NodeType::Agent
        && to_node.node_type() == NodeType::Vault
        && ty == WireType::Read;

    // Refuse a second vault that ACTUALLY HOLDS a key the agent already gets
    // from another one. Caught here, at the moment the operator makes the
    // wire, because the alternative is an agent that looks correctly
    // configured and silently runs as whichever account won. A vault that
    // only DECLARES the key does not compete for real (028 face 5) — see the
    // warning below instead.
    if is_vault_read {
        if let Ok(Some(a)) = crate::vault::find_ambiguity(conn, from, Some(to)) {
            return Err(BoardError::Ambiguous(a.to_string()));
        }
    }
    let warning = if is_vault_read {
        crate::vault::find_declared_overlap(conn, from, Some(to))
            .ok()
            .flatten()
            .map(|a| a.to_string())
    } else {
        None
    }
    .or_else(|| {
        endpoint_agent_ctx_warning(conn, &from_node, to, &to_node, ty)
            .ok()
            .flatten()
    });

    // Idempotent: re-creating an existing wire is a no-op, not an error.
    conn.execute(
        "INSERT OR IGNORE INTO wires (from_id,to_id,type,granted_by,created_at)
         VALUES (?1,?2,?3,?4,?5)",
        params![
            from.to_string(),
            to.to_string(),
            ty.as_str(),
            granted_by.map(|g| g.to_string()),
            Timestamp::now().to_rfc3339()
        ],
    )
    .map_err(|e| BoardError::NotFound(e.to_string()))?;
    Ok(warning)
}

/// Set whether an existing wire exposes its vault's values, returning whether
/// that changed anything, so the caller audits only real changes. `actor` and
/// `tier` go into that change's [`ExposeEvent`].
///
/// For the operator's control plane only: nothing an agent can reach, a grant
/// included, may call it. To create and set in one step, wrap [`add_wire`] and
/// this in a transaction, or a refusal here leaves the new wire behind.
pub fn set_wire_expose(
    conn: &Connection,
    from: Uuid,
    to: Uuid,
    ty: WireType,
    expose: bool,
    actor: &str,
    tier: Option<&str>,
) -> Result<bool, BoardError> {
    let node_type = |id: Uuid| {
        get(conn, id)
            .ok()
            .flatten()
            .map(|n| n.node_type())
            .ok_or_else(|| BoardError::NotFound(id.to_string()))
    };
    check_expose(node_type(from)?, node_type(to)?, ty, expose)?;

    let key = params![from.to_string(), to.to_string(), ty.as_str()];
    let missing = |e: rusqlite::Error| BoardError::NotFound(e.to_string());
    let current: Option<bool> = conn
        .query_row(
            "SELECT expose FROM wires WHERE from_id=?1 AND to_id=?2 AND type=?3",
            key,
            |r| r.get(0),
        )
        .optional()
        .map_err(missing)?;
    let Some(current) = current else {
        return Err(BoardError::NotFound(format!("{ty} wire {from} -> {to}")));
    };
    if current == expose {
        return Ok(false);
    }
    atomically(conn, || {
        conn.execute(
            "UPDATE wires SET expose=?4 WHERE from_id=?1 AND to_id=?2 AND type=?3",
            params![from.to_string(), to.to_string(), ty.as_str(), expose],
        )?;
        conn.execute(
            "INSERT INTO expose_events (from_id,to_id,expose,reason,at,actor,tier)
             VALUES (?1,?2,?3,'changed',?4,?5,?6)",
            params![
                from.to_string(),
                to.to_string(),
                expose,
                Timestamp::now().to_rfc3339(),
                actor,
                tier
            ],
        )?;
        Ok(())
    })
    .map_err(missing)?;
    Ok(true)
}

/// Update a node's name, position and config in place. The node's TYPE is not
/// updatable: `patch_node` re-tags any config patch with the existing type, so
/// a node can never change what kind of thing it is.
pub fn update(conn: &Connection, node: &Node) -> Result<(), BoardError> {
    update_with(conn, node, &[])
}

/// As [`update`], honouring the engine's SSRF allowlist for `tool` nodes.
pub fn update_with(
    conn: &Connection,
    node: &Node,
    allow_hosts: &[String],
) -> Result<(), BoardError> {
    wheel_board::validate_config_with(&node.config, allow_hosts)?;
    check_endpoint_path_unique(conn, node)?;

    // `t_<name>` is a table of its own, so it has to follow the node through
    // every shape the node can change into. A rename that did not carry the
    // table would leave every row unreachable from the new address; a node
    // that stops being a table and is not dropped leaves the rows behind with
    // nothing on the board addressing them -- and then the next table node to
    // claim that name inherits a stranger's data.
    let was = get(conn, node.id).ok().flatten();
    // Only when it CHANGES. A wire removed later leaves a dangling fallback
    // that spawn ignores; refusing every unrelated edit (a drag, a rename)
    // until it is repaired would punish the operator for the spawn check.
    let fallback_of = |n: &Node| n.config.as_agent().and_then(|a| a.fallback_vault);
    if was.as_ref().and_then(fallback_of) != fallback_of(node) {
        check_fallback_vault(conn, node)?;
    }
    let was_table = was
        .as_ref()
        .filter(|n| matches!(n.config, NodeConfig::Table(_)))
        .map(|n| n.name.clone());
    match (&was_table, &node.config) {
        (Some(old_name), NodeConfig::Table(_)) if old_name != &node.name => {
            tables::rename(conn, old_name, &node.name)
                .map_err(|e| BoardError::Storage(e.to_string()))?;
        }
        (Some(old_name), c) if !matches!(c, NodeConfig::Table(_)) => {
            tables::drop(conn, old_name).map_err(|e| BoardError::Storage(e.to_string()))?;
        }
        (None, NodeConfig::Table(cfg)) => {
            wheel_board::validate_table_name(node.name.as_str())
                .map_err(|e| BoardError::Storage(e.to_string()))?;
            tables::create(conn, &node.name, cfg)
                .map_err(|e| BoardError::Storage(e.to_string()))?;
        }
        _ => {}
    }

    let (ty, cfg) = split_config(&node.config);
    conn.execute(
        "UPDATE nodes SET name=?2, type=?3, config=?4, x=?5, y=?6, updated_at=?7 WHERE id=?1",
        params![
            node.id.to_string(),
            node.name.as_str(),
            ty,
            cfg,
            node.position.x,
            node.position.y,
            Timestamp::now().to_rfc3339()
        ],
    )
    .map_err(|e| match e {
        rusqlite::Error::SqliteFailure(f, _)
            if f.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            BoardError::NameTaken(node.name.to_string())
        }
        other => BoardError::NotFound(other.to_string()),
    })?;
    Ok(())
}

/// Observed state for an agent node. Absent rows read as the default
/// (`stopped`, unhosted) rather than erroring, so a board read never fails
/// because a state row has not been written yet.
pub fn agent_state(conn: &Connection, node_id: Uuid) -> Result<AgentState> {
    // Counted, not assumed. This was hardcoded 0, and the UI shows it: an
    // operator authenticating a blocked agent read "0 queued" and concluded
    // their message had been lost, which -- while a real data-loss bug was
    // being fixed -- told a scarier story than the truth.
    let queued: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE to_id = ?1 AND state = 'queued'",
            params![node_id.to_string()],
            |r| r.get(0),
        )
        .unwrap_or(0);

    // The node's own config, for `budget_status` below -- not on the
    // `agent_state` row, which only ever holds what the engine OBSERVES.
    // Computed here, once, so every caller of `agent_state` (the board, the
    // stall report, `/v1/cli/usage`) reads the identical number rather than
    // each joining spend against budget itself and risking the two drifting.
    let budget = get(conn, node_id)?.and_then(|n| n.config.as_agent().and_then(|a| a.budget));

    let s = conn
        .prepare(
            "SELECT status, session_id, last_activity, last_error, hosted_on, turns, usd,
                    resets_at, resume_at, quota, fallback_until, exposed_credentials
             FROM agent_state WHERE node_id = ?1",
        )?
        .query_row(params![node_id.to_string()], |r| {
            let status: String = r.get(0)?;
            let at = |i: usize| -> rusqlite::Result<Option<Timestamp>> {
                Ok(r.get::<_, Option<String>>(i)?
                    .and_then(|t| Timestamp::parse_rfc3339(&t).ok()))
            };
            let spend = wheel_board::Spend {
                turns: r.get::<_, i64>(5)? as u64,
                usd: r.get(6)?,
            };
            Ok(AgentState {
                status: serde_json::from_value(serde_json::Value::String(status))
                    .unwrap_or_default(),
                session_id: r.get(1)?,
                last_activity: at(2)?,
                last_error: r.get(3)?,
                hosted_on: r.get(4)?,
                queued_messages: queued as u32,
                exposed_credentials: r
                    .get::<_, Option<String>>(11)?
                    .and_then(|names| serde_json::from_str(&names).ok())
                    .unwrap_or_default(),
                budget_status: wheel_board::BudgetStatus::compute(spend, budget),
                spend: Some(spend),
                resets_at: at(7)?,
                resume_at: at(8)?,
                quota: r
                    .get::<_, Option<String>>(9)?
                    .and_then(|q| serde_json::from_str(&q).ok()),
                fallback_until: at(10)?,
            })
        })
        .optional()?;
    Ok(s.unwrap_or_default())
}

/// Park an agent on a closed usage window: status, the harness's reset time
/// and the engine's own resume time, written together.
pub fn set_rate_limited(
    conn: &Connection,
    node: Uuid,
    resets_at: Option<Timestamp>,
    resume_at: Timestamp,
    reason: &str,
) {
    set_status(
        conn,
        node,
        wheel_board::AgentStatus::RateLimited,
        Some(reason),
    );
    let _ = conn.execute(
        "UPDATE agent_state SET resets_at = ?2, resume_at = ?3 WHERE node_id = ?1",
        params![
            node.to_string(),
            resets_at.map(|t| t.to_rfc3339()),
            resume_at.to_rfc3339()
        ],
    );
}

/// Record the last usage window the harness reported.
pub fn set_quota(conn: &Connection, node: Uuid, quota: &wheel_board::QuotaWindow) {
    let _ = conn.execute(
        "UPDATE agent_state SET quota = ?2 WHERE node_id = ?1",
        params![
            node.to_string(),
            serde_json::to_string(quota).unwrap_or_default()
        ],
    );
}

pub fn set_fallback_until(conn: &Connection, node: Uuid, until: Option<Timestamp>) {
    let _ = conn.execute(
        "UPDATE agent_state SET fallback_until = ?2 WHERE node_id = ?1",
        params![node.to_string(), until.map(|t| t.to_rfc3339())],
    );
}

/// Record which credentials this agent's harness was given, by env name. An
/// empty list clears it.
pub fn set_exposed_credentials(conn: &Connection, node: Uuid, names: &[String]) -> Result<()> {
    conn.execute(
        "INSERT INTO agent_state (node_id, status, exposed_credentials)
         VALUES (?1, 'stopped', ?2)
         ON CONFLICT(node_id) DO UPDATE SET exposed_credentials = ?2",
        params![node.to_string(), serde_json::to_string(names)?],
    )?;
    Ok(())
}

/// Every agent parked on a closed usage window, with when it is due back.
pub fn rate_limited_agents(conn: &Connection) -> Result<Vec<(Uuid, Option<Timestamp>)>> {
    let mut stmt =
        conn.prepare("SELECT node_id, resume_at FROM agent_state WHERE status = 'rate_limited'")?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
    })?;
    Ok(rows
        .flatten()
        .filter_map(|(id, at)| {
            Some((
                id.parse().ok()?,
                at.and_then(|t| Timestamp::parse_rfc3339(&t).ok()),
            ))
        })
        .collect())
}

/// No two endpoint nodes may answer the same `(method, path)`.
///
/// `validate_endpoint_path` (wheel-core) claims paths "must be unambiguous"
/// in its own doc comment, but it is a pure function with no board access,
/// so it cannot be the thing that enforces it -- and nothing else was. The
/// practical failure mode: `ingress::match_endpoint` returns the FIRST
/// endpoint it finds at a path, so a second one at the same path does not
/// error, it silently shadows the first -- every hit is answered by
/// whichever node happens to sort first, and the operator's actually-wired
/// endpoint may never be reached at all.
///
/// A node's own id is always excluded: on create it is not in `existing` yet
/// (nothing to exclude), and on update editing an endpoint's OTHER fields
/// must not trip this against itself.
fn check_endpoint_path_unique(conn: &Connection, node: &Node) -> Result<(), BoardError> {
    let NodeConfig::Endpoint(cfg) = &node.config else {
        return Ok(());
    };
    let existing = list(conn).map_err(|e| BoardError::Storage(e.to_string()))?;
    if let Some(conflict) = existing.iter().find(|n| {
        n.id != node.id
            && matches!(&n.config, NodeConfig::Endpoint(other)
                if other.method == cfg.method && other.path == cfg.path)
    }) {
        return Err(BoardError::DuplicatePath(format!(
            "endpoint {:?} already answers {} {} -- two endpoints at the same \
             path is not a second listener, it is one of them silently \
             shadowing the other",
            conflict.name,
            cfg.method.as_str(),
            cfg.path
        )));
    }
    Ok(())
}

/// An agent's `fallback_vault` must name a vault it already reads, so the
/// fallback can never reach a credential the agent could not already reach.
fn check_fallback_vault(conn: &Connection, node: &Node) -> Result<(), BoardError> {
    let Some(vault) = node.config.as_agent().and_then(|a| a.fallback_vault) else {
        return Ok(());
    };
    crate::vault::check_fallback(conn, node.id, vault).map_err(BoardError::Fallback)
}

/// Set an agent's status directly. Used by auth to move a node out of
/// `needs_auth` once credentials arrive, so the queued message that stalled
/// there is delivered on the next start rather than sitting forever.
pub fn set_status(
    conn: &Connection,
    node: Uuid,
    status: wheel_board::AgentStatus,
    err: Option<&str>,
) {
    let _ = conn.execute(
        "INSERT INTO agent_state (node_id,status,last_activity,last_error)
         VALUES (?1,?2,?3,?4)
         ON CONFLICT(node_id) DO UPDATE SET status=?2, last_activity=?3, last_error=?4,
             resets_at=NULL, resume_at=NULL",
        params![
            node.to_string(),
            status.as_str(),
            Timestamp::now().to_rfc3339(),
            err
        ],
    );
}

/// Set or clear an agent's `last_error` without touching its status or its
/// `last_activity`: a warning about its credential must not also reset the
/// idle clock that decides when it parks.
pub fn set_last_error(conn: &Connection, node: Uuid, err: Option<&str>) {
    let _ = conn.execute(
        "UPDATE agent_state SET last_error = ?2 WHERE node_id = ?1",
        params![node.to_string(), err],
    );
}

pub fn remove_wire(conn: &Connection, from: Uuid, to: Uuid, ty: WireType) -> Result<bool> {
    remove_wire_by(conn, from, to, ty, UNATTRIBUTED, None)
}

/// [`remove_wire`], naming who did it in the [`ExposeEvent`] an exposed wire
/// leaves behind.
pub fn remove_wire_by(
    conn: &Connection,
    from: Uuid,
    to: Uuid,
    ty: WireType,
    actor: &str,
    tier: Option<&str>,
) -> Result<bool> {
    let key = params![from.to_string(), to.to_string(), ty.as_str()];
    let n = atomically(conn, || {
        conn.execute(
            "INSERT INTO expose_events (from_id,to_id,expose,reason,actor,tier,at)
             SELECT from_id, to_id, 0, 'removed', ?4, ?5, ?6 FROM wires
             WHERE from_id=?1 AND to_id=?2 AND type=?3 AND expose = 1",
            params![
                from.to_string(),
                to.to_string(),
                ty.as_str(),
                actor,
                tier,
                Timestamp::now().to_rfc3339()
            ],
        )?;
        conn.execute(
            "DELETE FROM wires WHERE from_id=?1 AND to_id=?2 AND type=?3",
            key,
        )
    })?;
    Ok(n > 0)
}

/// Run writes that must land together. A savepoint, not a transaction: the
/// caller may already be in one.
fn atomically<T>(
    conn: &Connection,
    write: impl FnOnce() -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    conn.execute_batch("SAVEPOINT board_write")?;
    let result = write().and_then(|v| conn.execute_batch("RELEASE board_write").map(|()| v));
    if result.is_err() {
        let _ = conn.execute_batch("ROLLBACK TO board_write; RELEASE board_write");
    }
    result
}

#[cfg(test)]
mod fallback_tests {
    use super::*;
    use wheel_board::{AgentConfig, CtxConfig, VaultConfig};

    fn node(name: &str, config: NodeConfig) -> Node {
        Node::new(
            Uuid::new_v4(),
            name.parse().unwrap(),
            Position::default(),
            config,
        )
    }

    fn with_fallback(agent: &Node, fallback: Option<Uuid>) -> Node {
        let mut n = agent.clone();
        if let NodeConfig::Agent(a) = &mut n.config {
            a.fallback_vault = fallback;
        }
        n
    }

    fn refusal(r: Result<(), BoardError>) -> String {
        match r {
            Err(BoardError::Fallback(m)) => m,
            other => panic!("expected a fallback refusal, got {other:?}"),
        }
    }

    /// The property the whole fallback rests on: it can never reach a
    /// credential the agent could not already `wheel secret get`.
    #[test]
    fn a_fallback_vault_must_be_a_vault_the_agent_already_reads() {
        let c = crate::db::open_memory().unwrap();
        let standby = node(
            "standby",
            NodeConfig::Vault(VaultConfig {
                keys: vec!["ANTHROPIC_API_KEY".into()],
            }),
        );
        let notes = node(
            "notes",
            NodeConfig::Ctx(CtxConfig {
                markdown: String::new(),
            }),
        );
        create(&c, &standby).unwrap();
        create(&c, &notes).unwrap();

        let agent = node("worker", NodeConfig::Agent(AgentConfig::default()));
        let born = with_fallback(&agent, Some(standby.id));
        assert!(
            refusal(create(&c, &born)).contains("read wire"),
            "a node being created has no wires, so a fallback there is always refused"
        );
        create(&c, &agent).unwrap();

        assert!(
            refusal(update(&c, &with_fallback(&agent, Some(Uuid::new_v4()))))
                .contains("not a node")
        );
        assert!(refusal(update(&c, &with_fallback(&agent, Some(notes.id)))).contains("not a vault"));
        assert!(
            refusal(update(&c, &with_fallback(&agent, Some(standby.id)))).contains("read wire"),
            "a vault the agent cannot read is exactly the widening this refuses"
        );

        add_wire(&c, agent.id, standby.id, WireType::Read, None).unwrap();
        let chosen = with_fallback(&agent, Some(standby.id));
        update(&c, &chosen).expect("a vault the agent reads is a valid fallback");

        // Removed afterwards: spawn ignores it, and an unrelated edit is not
        // held hostage to the dangling reference.
        remove_wire(&c, agent.id, standby.id, WireType::Read).unwrap();
        let mut edited = chosen.clone();
        if let NodeConfig::Agent(a) = &mut edited.config {
            a.system_prompt = "still editable".into();
        }
        update(&c, &edited).expect("an edit that leaves the fallback alone is not re-judged");

        // ...but choosing it again is judged again.
        update(&c, &with_fallback(&edited, None)).unwrap();
        assert!(
            refusal(update(&c, &with_fallback(&edited, Some(standby.id)))).contains("read wire")
        );
    }
}

#[cfg(test)]
mod tests {
    /// BUG-031: one unparseable node id turned `GET /v1/board` into a 500.
    ///
    /// The follow-on to the boot fix, and quieter than the bug it replaced
    /// rather than smaller: the engine now BOOTS and /healthz answers 200, so
    /// the system looks healthy while the operator's board is a 500. Before,
    /// the engine refused to start — impossible to mistake for health.
    ///
    /// The board is also the thing that would have told them WHICH node was
    /// wrong, so failing whole removes the evidence along with the board.
    #[test]
    fn one_unreadable_row_does_not_take_the_whole_board_with_it() {
        let conn = mem();
        create(&conn, &ctx("before")).unwrap();
        create(&conn, &ctx("after")).unwrap();
        conn.execute(
            "INSERT INTO nodes (id, name, type, config, x, y, created_at, updated_at)
             VALUES ('not-a-uuid', 'middle', 'ctx', '{\"markdown\":\"\"}', 0, 0, '', '')",
            [],
        )
        .unwrap();

        let nodes = list(&conn).expect("one bad row must not fail the whole board read");
        let names: Vec<_> = nodes.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["after", "before"],
            "every readable node must still be served; only the unreadable row is left out"
        );
    }

    #[test]
    fn spend_accumulates_across_calls() {
        let conn = mem();
        let a = agent("counted");
        create(&conn, &a).unwrap();

        add_spend(&conn, a.id, 1, 0.25).unwrap();
        add_spend(&conn, a.id, 1, 0.25).unwrap();

        let s = agent_state(&conn, a.id).unwrap().spend.unwrap_or_default();
        assert_eq!(s.turns, 2);
        assert!((s.usd - 0.5).abs() < 1e-9, "got {}", s.usd);
    }

    /// PM's reviewers flagged this and it is the dangerous half of the i16
    /// change: a row already outside +/-32767 must CLAMP on the way out, not
    /// fail to load.
    ///
    /// The contract says out of range "clamps and returns what it stored". A
    /// read that errors instead turns one legacy row into a board that will not
    /// load at all — the opposite of the ruling, and a far worse failure than
    /// the one the change was meant to prevent. The boot migration normally
    /// snaps these rows first; this asserts the read path is safe on its own,
    /// because a migration that has not run yet (a restore, a copied volume, a
    /// future code path that opens without migrating) must not be load-bearing
    /// for whether the engine can read its own board.
    #[test]
    fn a_row_outside_the_bounds_clamps_on_read_rather_than_failing_to_load() {
        let conn = mem();
        let node = ctx("legacy");
        create(&conn, &node).unwrap();
        // Written straight past `Position`, which is the only thing that would
        // otherwise have clamped it.
        conn.execute(
            "UPDATE nodes SET x = ?2, y = ?3 WHERE id = ?1",
            rusqlite::params![node.id.to_string(), 99999.4_f64, -99999.6_f64],
        )
        .unwrap();

        let got = get(&conn, node.id)
            .expect("an out-of-range row must load")
            .expect("the node is still there");
        assert_eq!(got.position.x, i16::MAX);
        assert_eq!(got.position.y, i16::MIN);
    }

    use super::*;
    use wheel_board::*;

    fn mem() -> Connection {
        crate::db::open_memory().unwrap()
    }

    fn node(name: &str, config: NodeConfig) -> Node {
        Node::new(
            Uuid::new_v4(),
            NodeName::new(name).unwrap(),
            Position::default(),
            config,
        )
    }

    fn agent(name: &str) -> Node {
        node(name, NodeConfig::Agent(AgentConfig::default()))
    }

    fn ctx(name: &str) -> Node {
        node(
            name,
            NodeConfig::Ctx(CtxConfig {
                markdown: "hello".into(),
            }),
        )
    }

    fn table(name: &str, columns: &[&str]) -> Node {
        node(
            name,
            NodeConfig::Table(TableConfig {
                columns: columns
                    .iter()
                    .map(|c| Column {
                        name: Ident::new(*c).unwrap(),
                        column_type: ColumnType::Text,
                    })
                    .collect(),
            }),
        )
    }

    fn table_cfg(n: &Node) -> &TableConfig {
        match &n.config {
            NodeConfig::Table(c) => c,
            _ => unreachable!(),
        }
    }

    /// W1 / WOW-table-survives-restart -- and now WITHOUT one. The node
    /// survived, its table did not; `board::ensure_tables` (boot) covers a
    /// restart, but the wheel-dev incident this is named for happened on a
    /// LIVE engine nobody restarted (QA's `WOW-table-survives-restart`, hit
    /// for real on the reports table). `tables::list_rows`/`get_row`/
    /// `put_row` now re-ensure on every access, so this must self-heal with
    /// no `ensure_tables` call in between.
    ///
    /// QA's two assertions, and the second is the one that matters: a table
    /// rebuilt from a DEFAULT shape rather than from the node's config would
    /// read as empty and pass the first, then reject the columns the operator
    /// configured. That would look like a fix.
    #[test]
    fn a_table_node_whose_table_vanished_gets_it_back_with_its_own_columns() {
        let c = mem();
        let n = table("reports", &["title"]);
        create(&c, &n).unwrap();

        // What a restore/migrate does to the file: the node row survives, the
        // user table does not.
        c.execute_batch("DROP TABLE t_reports").unwrap();

        // (1) The read works and is empty -- never "no such table" -- with NO
        // boot/`ensure_tables` call in between. Restoring the old
        // `list_rows`/`get_row`/`put_row` (without their own `ensure` call)
        // makes this fail again with "no such table: t_reports": checked.
        assert!(tables::list_rows(&c, &n.name, table_cfg(&n), 10, 0)
            .unwrap()
            .is_empty());
        // (2) And it is THIS node's schema, not a default one.
        tables::put_row(
            &c,
            &n.name,
            table_cfg(&n),
            "r1",
            &serde_json::json!({ "title": "week 1" }),
        )
        .expect("the restored table must accept the node's configured columns");
    }

    /// A column added to a table node's config after the table was built is
    /// present after a restart, rather than failing every write that uses it.
    #[test]
    fn a_column_added_to_the_config_appears_on_the_next_boot() {
        let c = mem();
        let mut n = table("reports", &["title"]);
        create(&c, &n).unwrap();

        tables::put_row(
            &c,
            &n.name,
            table_cfg(&n),
            "r1",
            &serde_json::json!({ "title": "week 1" }),
        )
        .unwrap();

        n.config = NodeConfig::Table(TableConfig {
            columns: ["title", "author"]
                .iter()
                .map(|col| Column {
                    name: Ident::new(*col).unwrap(),
                    column_type: ColumnType::Text,
                })
                .collect(),
        });
        update(&c, &n).unwrap();
        ensure_tables(&c).unwrap();

        tables::put_row(
            &c,
            &n.name,
            table_cfg(&n),
            "r2",
            &serde_json::json!({ "title": "week 2", "author": "pm" }),
        )
        .expect("a column added to the config must exist in sqlite after a boot");

        // And the rows that were already there are still there. Adding a
        // column by rebuilding the table would satisfy every assertion above
        // and quietly discard the operator's data -- the second session of
        // mine that fixed this bug in parallel asserted it and I had not.
        let rows = tables::list_rows(&c, &n.name, table_cfg(&n), 10, 0).unwrap();
        assert_eq!(rows.len(), 2, "the pre-existing row was lost: {rows:?}");
        assert_eq!(rows[0]["title"], "week 1");
        assert_eq!(rows[0]["author"], serde_json::Value::Null);
    }

    /// A table node's rows must not outlive it, and a new node that reuses the
    /// name must get a table built from ITS config -- not adopt what was
    /// there.
    ///
    /// The route matters: deleting a table node has always dropped its table,
    /// so a delete-then-recreate test passes whether or not the adoption bug
    /// is present (mine did, and I only found that by putting the bug back).
    /// The table outlives its node when the node stops BEING a table --
    /// `PATCH /v1/nodes/:id` with a config of another type -- after which the
    /// delete no longer recognises it as one.
    #[test]
    fn a_reused_table_name_does_not_inherit_the_previous_nodes_data_or_columns() {
        let c = mem();

        let mut first = table("ledger", &["amount"]);
        create(&c, &first).unwrap();
        tables::put_row(
            &c,
            &first.name,
            table_cfg(&first),
            "r1",
            &serde_json::json!({ "amount": "40000" }),
        )
        .unwrap();
        // Positive control: the assertions below say nothing unless there was
        // something to inherit.
        assert_eq!(
            tables::list_rows(&c, &first.name, table_cfg(&first), 10, 0)
                .unwrap()
                .len(),
            1
        );

        first.config = NodeConfig::Ctx(CtxConfig {
            markdown: "not a table any more".into(),
        });
        update(&c, &first).unwrap();
        assert!(delete(&c, first.id).unwrap());

        let second = table("ledger", &["note"]);
        create(&c, &second).unwrap();

        // (1) The new node's table is empty. The operator did not write those
        // rows and must not be shown them.
        assert!(
            tables::list_rows(&c, &second.name, table_cfg(&second), 10, 0)
                .unwrap()
                .is_empty(),
            "the new node inherited the previous node's rows"
        );

        // (2) And it is THIS node's schema. A table rebuilt from a default
        // shape would pass (1) and fail here, which is what makes (1) alone
        // an unreliable gate.
        tables::put_row(
            &c,
            &second.name,
            table_cfg(&second),
            "r1",
            &serde_json::json!({ "note": "fresh" }),
        )
        .expect("the rebuilt table must accept the node's configured columns");
        assert_eq!(
            tables::list_rows(&c, &second.name, table_cfg(&second), 10, 0).unwrap(),
            vec![serde_json::json!({ "key": "r1", "note": "fresh" })]
        );
    }

    /// The same orphaning route, stated as its own property: a node that stops
    /// being a table takes its rows with it.
    #[test]
    fn a_node_that_stops_being_a_table_drops_its_rows() {
        let c = mem();
        let mut n = table("ledger", &["amount"]);
        create(&c, &n).unwrap();
        tables::put_row(
            &c,
            &n.name,
            table_cfg(&n),
            "r1",
            &serde_json::json!({ "amount": "40000" }),
        )
        .unwrap();

        n.config = NodeConfig::Ctx(CtxConfig {
            markdown: "not a table any more".into(),
        });
        update(&c, &n).unwrap();

        let surviving: i64 = c
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='t_ledger'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(surviving, 0, "t_ledger outlived the table node");
    }

    #[test]
    fn a_node_round_trips_through_storage_with_its_type_intact() {
        let c = mem();
        for n in [
            agent("planner"),
            ctx("notes"),
            node(
                "store",
                NodeConfig::Table(TableConfig {
                    columns: vec![Column {
                        name: Ident::new("title").unwrap(),
                        column_type: ColumnType::Text,
                    }],
                }),
            ),
            node("files", NodeConfig::Chest(ChestConfig {})),
        ] {
            create(&c, &n).unwrap();
            let back = get(&c, n.id).unwrap().expect("node should exist");
            assert_eq!(back, n, "round-trip failed for {}", n.name);
        }
    }

    #[test]
    fn duplicate_names_are_refused_because_a_name_is_an_address() {
        let c = mem();
        create(&c, &agent("worker")).unwrap();
        let err = create(&c, &ctx("worker")).unwrap_err();
        assert!(matches!(err, BoardError::NameTaken(n) if n == "worker"));
    }

    #[test]
    fn an_invalid_config_never_reaches_storage() {
        let c = mem();
        // Endpoint path traversal is rejected by wheel-core's validator, and
        // storage must not be reachable around it.
        let bad = node(
            "hook",
            NodeConfig::Endpoint(EndpointConfig {
                method: HttpMethod::Post,
                path: "/a/../b".into(),
                response_mode: ResponseMode::Ack,
                auth: EndpointAuth::None,
            }),
        );
        assert!(create(&c, &bad).is_err());
        assert!(list(&c).unwrap().is_empty());
    }

    fn endpoint_at(name: &str, method: HttpMethod, path: &str) -> Node {
        node(
            name,
            NodeConfig::Endpoint(EndpointConfig {
                method,
                path: path.into(),
                response_mode: ResponseMode::Ack,
                auth: EndpointAuth::None,
            }),
        )
    }

    /// `validate_endpoint_path`'s own doc comment (wheel-core) claims paths
    /// "must be unambiguous" -- adversary found that nothing enforced it:
    /// `ingress::match_endpoint` silently returns the FIRST endpoint it
    /// finds at a `(method, path)`, so a second one at the same address does
    /// not error, it shadows the first.
    #[test]
    fn a_second_endpoint_at_the_same_method_and_path_is_refused() {
        let c = mem();
        let first = endpoint_at("hook-a", HttpMethod::Post, "/hook");
        create(&c, &first).unwrap();

        let second = endpoint_at("hook-b", HttpMethod::Post, "/hook");
        let err = create(&c, &second).unwrap_err();
        assert!(matches!(err, BoardError::DuplicatePath(_)), "got {err:?}");
        // The first endpoint's own node is untouched and still alone.
        assert_eq!(list(&c).unwrap().len(), 1);
    }

    /// Same path, different METHOD, is not a conflict -- `match_endpoint`
    /// keys on the pair, and two endpoints answering GET and POST at the
    /// same path is an ordinary REST-ish shape, not ambiguity.
    #[test]
    fn the_same_path_with_a_different_method_is_not_a_conflict() {
        let c = mem();
        create(&c, &endpoint_at("hook-get", HttpMethod::Get, "/hook")).unwrap();
        create(&c, &endpoint_at("hook-post", HttpMethod::Post, "/hook")).unwrap();
        assert_eq!(list(&c).unwrap().len(), 2);
    }

    /// The same check fires on UPDATE -- editing an endpoint's path to
    /// collide with an existing one must be refused, not just refused at
    /// creation time.
    #[test]
    fn editing_an_endpoints_path_into_a_collision_is_also_refused() {
        let c = mem();
        create(&c, &endpoint_at("hook-a", HttpMethod::Post, "/hook-a")).unwrap();
        let mut b = endpoint_at("hook-b", HttpMethod::Post, "/hook-b");
        create(&c, &b).unwrap();

        b.config = NodeConfig::Endpoint(EndpointConfig {
            method: HttpMethod::Post,
            path: "/hook-a".into(),
            response_mode: ResponseMode::Ack,
            auth: EndpointAuth::None,
        });
        let err = update(&c, &b).unwrap_err();
        assert!(matches!(err, BoardError::DuplicatePath(_)), "got {err:?}");
    }

    /// The exclusion is BY ID, not "any endpoint with this name": saving an
    /// endpoint's OTHER fields (e.g. flipping auth mode) without touching its
    /// path or method must never trip this against itself.
    #[test]
    fn updating_an_endpoints_other_fields_does_not_trip_the_check_against_itself() {
        let c = mem();
        let mut e = endpoint_at("hook", HttpMethod::Post, "/hook");
        create(&c, &e).unwrap();

        e.config = NodeConfig::Endpoint(EndpointConfig {
            method: HttpMethod::Post,
            path: "/hook".into(),
            response_mode: ResponseMode::Ack,
            auth: EndpointAuth::Bearer {
                vault_ref: "v/k".into(),
            },
        });
        update(&c, &e).unwrap();
    }

    #[test]
    fn wires_are_checked_against_the_matrix_at_the_storage_boundary() {
        let c = mem();
        let a = agent("a");
        let b = agent("b");
        let n = ctx("notes");
        create(&c, &a).unwrap();
        create(&c, &b).unwrap();
        create(&c, &n).unwrap();

        // Allowed.
        add_wire(&c, a.id, b.id, WireType::Send, None).unwrap();
        add_wire(&c, a.id, n.id, WireType::Read, None).unwrap();
        add_wire(&c, n.id, a.id, WireType::Send, None).unwrap();

        // Denied by the matrix: nothing may write to an agent.
        assert!(add_wire(&c, a.id, b.id, WireType::Write, None).is_err());
        // Denied: ctx has no read wire to an agent.
        assert!(add_wire(&c, n.id, a.id, WireType::Read, None).is_err());
        // Denied: self-wire, even though agent->agent send is a legal pair.
        assert!(add_wire(&c, a.id, a.id, WireType::Send, None).is_err());
        // Denied: unknown node.
        assert!(add_wire(&c, a.id, Uuid::new_v4(), WireType::Send, None).is_err());

        let wires = wires_from(&c, a.id).unwrap();
        assert_eq!(wires.len(), 2, "only the two allowed wires were stored");
    }

    #[test]
    fn creating_the_same_wire_twice_is_idempotent() {
        let c = mem();
        let a = agent("a");
        let b = agent("b");
        create(&c, &a).unwrap();
        create(&c, &b).unwrap();
        add_wire(&c, a.id, b.id, WireType::Send, None).unwrap();
        add_wire(&c, a.id, b.id, WireType::Send, None).unwrap();
        assert_eq!(wires_from(&c, a.id).unwrap().len(), 1);
    }

    fn endpoint(name: &str, auth: EndpointAuth) -> Node {
        node(
            name,
            NodeConfig::Endpoint(EndpointConfig {
                method: HttpMethod::Post,
                path: "/hook".into(),
                response_mode: ResponseMode::Ack,
                auth,
            }),
        )
    }

    /// Finding 043: the plain case. No ctx write wire on the agent yet, so
    /// the warning is the direct-exposure one, not the addendum's.
    #[test]
    fn an_unauthenticated_endpoint_to_agent_warns_plainly_with_no_ctx_write() {
        let c = mem();
        let hook = endpoint("hook", EndpointAuth::None);
        let a = agent("reader");
        create(&c, &hook).unwrap();
        create(&c, &a).unwrap();

        let warning = add_wire(&c, hook.id, a.id, WireType::Send, None).unwrap();
        let msg = warning.expect("an unauthenticated endpoint -> agent wire must warn");
        assert!(msg.contains("043"), "{msg}");
        assert!(msg.contains("reader"), "{msg}");
        assert!(
            !msg.contains("reinjected"),
            "no ctx write exists yet, so this must not claim the addendum's worse blast \
             radius: {msg}"
        );
    }

    /// Finding 043's addendum, drawn endpoint-leg-last: the agent already
    /// writes a ctx when the unauthenticated endpoint wire is added, so the
    /// combination is dangerous from the moment this wire is created.
    #[test]
    fn an_unauthenticated_endpoint_to_agent_that_already_writes_ctx_warns_the_addendum() {
        let c = mem();
        let hook = endpoint("hook", EndpointAuth::None);
        let a = agent("reader");
        let notes = ctx("notes");
        create(&c, &hook).unwrap();
        create(&c, &a).unwrap();
        create(&c, &notes).unwrap();
        add_wire(&c, a.id, notes.id, WireType::Write, None).unwrap();

        let warning = add_wire(&c, hook.id, a.id, WireType::Send, None).unwrap();
        let msg = warning.expect("the amplified chain must warn");
        assert!(msg.contains("043"), "{msg}");
        assert!(
            msg.contains("notes"),
            "must name the ctx that gets reinjected: {msg}"
        );
        assert!(msg.contains("reinjected"), "{msg}");
    }

    /// Same chain, ctx-leg-last: the unauthenticated endpoint->agent wire
    /// already exists, and THIS wire (agent->ctx write) is what completes the
    /// dangerous combination -- so it must be the one that warns, since it is
    /// the wire the operator is drawing right now.
    #[test]
    fn writing_a_ctx_that_completes_an_existing_unauthenticated_endpoint_chain_warns() {
        let c = mem();
        let hook = endpoint("hook", EndpointAuth::None);
        let a = agent("reader");
        let notes = ctx("notes");
        create(&c, &hook).unwrap();
        create(&c, &a).unwrap();
        create(&c, &notes).unwrap();
        add_wire(&c, hook.id, a.id, WireType::Send, None).unwrap();

        let warning = add_wire(&c, a.id, notes.id, WireType::Write, None).unwrap();
        let msg = warning.expect("completing the chain from the ctx side must also warn");
        assert!(msg.contains("043"), "{msg}");
        assert!(msg.contains("notes"), "{msg}");
        assert!(msg.contains("reinjected"), "{msg}");
    }

    /// A `Bearer`-authenticated endpoint is exactly what finding 043's fix
    /// tells operators to switch to, so it must never trip the warning it is
    /// the recommended escape from -- otherwise the warning cannot be
    /// resolved and stops meaning anything.
    #[test]
    fn a_bearer_authenticated_endpoint_to_agent_does_not_warn() {
        let c = mem();
        let hook = endpoint(
            "hook",
            EndpointAuth::Bearer {
                vault_ref: "secrets/k".into(),
            },
        );
        let a = agent("reader");
        let notes = ctx("notes");
        create(&c, &hook).unwrap();
        create(&c, &a).unwrap();
        create(&c, &notes).unwrap();
        add_wire(&c, a.id, notes.id, WireType::Write, None).unwrap();

        let warning = add_wire(&c, hook.id, a.id, WireType::Send, None).unwrap();
        assert!(
            warning.is_none(),
            "an authenticated endpoint must not trip finding 043's warning: {warning:?}"
        );
    }

    /// An agent writing a ctx with no unauthenticated endpoint anywhere near
    /// it is the ordinary, undangerous case and must stay silent.
    #[test]
    fn writing_a_ctx_with_no_unauthenticated_endpoint_in_the_picture_does_not_warn() {
        let c = mem();
        let a = agent("writer");
        let notes = ctx("notes");
        create(&c, &a).unwrap();
        create(&c, &notes).unwrap();

        let warning = add_wire(&c, a.id, notes.id, WireType::Write, None).unwrap();
        assert!(warning.is_none(), "{warning:?}");
    }

    #[test]
    fn deleting_a_node_removes_wires_in_both_directions() {
        let c = mem();
        let a = agent("a");
        let n = ctx("notes");
        create(&c, &a).unwrap();
        create(&c, &n).unwrap();
        add_wire(&c, a.id, n.id, WireType::Read, None).unwrap();
        add_wire(&c, n.id, a.id, WireType::Send, None).unwrap();

        assert!(delete(&c, n.id).unwrap());

        // Both the outgoing wire from the deleted node and the incoming wire
        // pointing at it must be gone, or the board would keep a dangling edge.
        assert!(wires_from(&c, a.id).unwrap().is_empty());
        assert!(wires_to(&c, a.id).unwrap().is_empty());
        assert!(get(&c, n.id).unwrap().is_none());
    }

    #[test]
    fn a_node_carries_its_outgoing_wires_when_listed() {
        let c = mem();
        let a = agent("a");
        let n = ctx("notes");
        create(&c, &a).unwrap();
        create(&c, &n).unwrap();
        add_wire(&c, a.id, n.id, WireType::Read, None).unwrap();
        add_wire(&c, a.id, n.id, WireType::Write, None).unwrap();

        let listed = list(&c).unwrap();
        let a_listed = listed.iter().find(|x| x.id == a.id).unwrap();
        assert_eq!(a_listed.wires.len(), 2);
        // ...and only OUTGOING ones (§3: "OUTGOING wires only").
        let n_listed = listed.iter().find(|x| x.id == n.id).unwrap();
        assert!(n_listed.wires.is_empty());
    }

    #[test]
    fn lookup_by_name_works_because_names_are_how_agents_address_nodes() {
        let c = mem();
        let n = ctx("house-style");
        create(&c, &n).unwrap();
        assert_eq!(get_by_name(&c, "house-style").unwrap().unwrap().id, n.id);
        assert!(get_by_name(&c, "nope").unwrap().is_none());
    }

    /// `queued_messages` was hardcoded 0 while a real data-loss bug was being
    /// fixed, so the field said "your message is gone" at exactly the moment
    /// an operator was checking whether it was. The number the UI shows must
    /// come from the messages table, not from a literal.
    #[test]
    fn queued_messages_counts_what_is_actually_queued() {
        let c = mem();
        let a = agent("counted");
        let b = agent("other");
        create(&c, &a).unwrap();
        create(&c, &b).unwrap();
        assert_eq!(agent_state(&c, a.id).unwrap().queued_messages, 0);

        for body in ["one", "two"] {
            crate::db::messages::enqueue(&c, MessageSender::User, a.id, body.into(), None, None)
                .unwrap();
        }
        crate::db::messages::enqueue(&c, MessageSender::User, b.id, "theirs".into(), None, None)
            .unwrap();

        assert_eq!(agent_state(&c, a.id).unwrap().queued_messages, 2);
        // ...and it is per agent, not a board-wide total.
        assert_eq!(agent_state(&c, b.id).unwrap().queued_messages, 1);

        // A delivered message is no longer waiting, and a requeued one is
        // waiting again -- which is the needs_auth path an operator watches.
        let m = crate::db::messages::next_for_delivery(&c, a.id, 0)
            .unwrap()
            .unwrap();
        crate::db::messages::advance(&c, m.id, MessageState::Delivered).unwrap();
        assert_eq!(agent_state(&c, a.id).unwrap().queued_messages, 1);

        crate::db::messages::requeue_all_undelivered(&c, a.id, "harness died").unwrap();
        assert_eq!(
            agent_state(&c, a.id).unwrap().queued_messages,
            2,
            "a requeued message must count as queued again"
        );
    }
}

#[cfg(test)]
mod extension_tests {
    use super::*;
    use wheel_board::{AgentConfig, ExtensionConfig};

    #[test]
    fn an_unregistered_kind_loads_but_cannot_be_wired() {
        let c = crate::db::open_memory().unwrap();
        let node = |name: &str, config| {
            Node::new(
                Uuid::new_v4(),
                name.parse().unwrap(),
                Position::default(),
                config,
            )
        };
        let looper = node(
            "looper",
            NodeConfig::Extension(ExtensionConfig {
                extension: "wheel.std".parse().unwrap(),
                kind: "loop".parse().unwrap(),
                version: 1,
                settings: Default::default(),
            }),
        );
        let worker = node("worker", NodeConfig::Agent(AgentConfig::default()));
        create(&c, &looper).unwrap();
        create(&c, &worker).unwrap();

        let refused = add_wire(&c, looper.id, worker.id, WireType::Send, None);

        assert!(matches!(refused, Err(BoardError::UnregisteredKind(_))));
        let loaded = get(&c, looper.id).unwrap().unwrap();
        assert_eq!(loaded.config, looper.config);
        assert!(loaded.wires.is_empty());
    }
}

#[cfg(test)]
mod expose_tests {
    use super::*;
    use wheel_board::{AgentConfig, VaultConfig};

    fn node(conn: &Connection, name: &str, ty: &str) -> Uuid {
        let id = Uuid::new_v4();
        conn.execute(
            "INSERT INTO nodes (id,name,type,config,x,y,created_at,updated_at)
             VALUES (?1,?2,?3,'{}',0,0,'','')",
            params![id.to_string(), name, ty],
        )
        .unwrap();
        id
    }

    /// A row as a release without `expose` wrote it.
    fn old_wire(conn: &Connection, from: Uuid, to: Uuid, ty: &str) {
        conn.execute(
            "INSERT INTO wires (from_id,to_id,type,created_at) VALUES (?1,?2,?3,'')",
            params![from.to_string(), to.to_string(), ty],
        )
        .unwrap();
    }

    fn exposed(conn: &Connection, from: Uuid, to: Uuid) -> bool {
        conn.query_row(
            "SELECT expose FROM wires WHERE from_id=?1 AND to_id=?2",
            params![from.to_string(), to.to_string()],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn an_upgrade_exposes_the_existing_agent_and_script_vault_wires_only() {
        let dir = std::env::temp_dir().join(format!("wheel-expose-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("wheel.db");

        let (agent, script, tool, vault, ctx, late);
        {
            // Put the database back to how the release before this one left it.
            let conn = crate::db::open(&path).unwrap();
            conn.execute_batch(
                "DROP TRIGGER wires_inserted_unexposed;
                 ALTER TABLE wires DROP COLUMN expose",
            )
            .unwrap();
            agent = agent_node(&conn, "a");
            script = node(&conn, "s", "script");
            tool = node(&conn, "t", "tool");
            vault = vault_node(&conn, "v");
            ctx = node(&conn, "c", "ctx");
            late = node(&conn, "late", "agent");
            old_wire(&conn, agent, vault, "read");
            old_wire(&conn, script, vault, "read");
            old_wire(&conn, tool, vault, "read");
            old_wire(&conn, agent, ctx, "read");
        }

        let conn = crate::db::open(&path).unwrap();
        assert!(exposed(&conn, agent, vault));
        assert!(exposed(&conn, script, vault));
        assert!(!exposed(&conn, tool, vault), "a tool is never given values");
        assert!(!exposed(&conn, agent, ctx));

        let mut expected = vec![(agent, vault), (script, vault)];
        expected.sort_unstable();
        assert_eq!(exposed_by_upgrade(&conn).unwrap(), expected);
        let events = expose_events_since(&conn, 0).unwrap().events;
        assert_eq!(events.len(), 2);
        assert!(events
            .iter()
            .all(|e| e.actor == "system:migrate" && e.tier.is_none()));
        assert!(events
            .iter()
            .all(|e| e.expose && e.to == vault && e.reason == ExposeReason::Migrated));

        // A wire made after the upgrade exposes nothing, and a later boot
        // neither changes that nor records anything again.
        old_wire(&conn, late, vault, "read");
        drop(conn);
        let conn = crate::db::open(&path).unwrap();
        assert!(!exposed(&conn, late, vault));
        assert_eq!(expose_events_since(&conn, 0).unwrap().events, events);

        // Only what is exposed now is listed: not an unexposed wire, nor a
        // removed one. The history stays, even when the node is gone.
        set_wire_expose(&conn, agent, vault, WireType::Read, false, "op", None).unwrap();
        assert_eq!(exposed_by_upgrade(&conn).unwrap(), [(script, vault)]);
        set_wire_expose(&conn, agent, vault, WireType::Read, true, "op", None).unwrap();
        assert_eq!(exposed_by_upgrade(&conn).unwrap().len(), 2);
        set_wire_expose(&conn, agent, vault, WireType::Read, false, "op", None).unwrap();
        conn.execute(
            "DELETE FROM nodes WHERE id = ?1",
            params![script.to_string()],
        )
        .unwrap();
        assert!(exposed_by_upgrade(&conn).unwrap().is_empty());
        let after = expose_events_since(&conn, events[1].id).unwrap().events;
        assert_eq!(
            after
                .iter()
                .map(|e| (e.from, e.expose, e.reason))
                .collect::<Vec<_>>(),
            [
                (agent, false, ExposeReason::Changed),
                (agent, true, ExposeReason::Changed),
                (agent, false, ExposeReason::Changed)
            ]
        );
        assert_eq!(expose_events_since(&conn, 0).unwrap().events.len(), 5);

        drop(conn);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_new_board_exposes_nothing_and_a_new_wire_reads_back_unexposed() {
        let conn = crate::db::open_memory().unwrap();
        assert!(exposed_by_upgrade(&conn).unwrap().is_empty());

        let make = |name: &str, config| {
            let node = Node::new(
                Uuid::new_v4(),
                name.parse().unwrap(),
                Position::default(),
                config,
            );
            create(&conn, &node).unwrap();
            node.id
        };
        let agent = make("a", NodeConfig::Agent(AgentConfig::default()));
        let vault = make("v", NodeConfig::Vault(VaultConfig { keys: vec![] }));
        add_wire(&conn, agent, vault, WireType::Read, None).unwrap();
        assert_eq!(
            wires_from(&conn, agent).unwrap(),
            [Wire::new(vault, WireType::Read)]
        );

        conn.execute("UPDATE wires SET expose = 1", []).unwrap();
        assert!(wires_from(&conn, agent).unwrap()[0].expose);
        // Making the same wire again neither sets nor clears it.
        add_wire(&conn, agent, vault, WireType::Read, None).unwrap();
        assert!(wires_from(&conn, agent).unwrap()[0].expose);
    }

    fn made(conn: &Connection, name: &str, config: NodeConfig) -> Uuid {
        let node = Node::new(
            Uuid::new_v4(),
            name.parse().unwrap(),
            Position::default(),
            config,
        );
        create(conn, &node).unwrap();
        node.id
    }

    fn vault_node(conn: &Connection, name: &str) -> Uuid {
        made(conn, name, NodeConfig::Vault(VaultConfig { keys: vec![] }))
    }

    fn agent_node(conn: &Connection, name: &str) -> Uuid {
        made(conn, name, NodeConfig::Agent(AgentConfig::default()))
    }

    fn exposes(conn: &Connection, from: Uuid) -> bool {
        wires_from(conn, from).unwrap()[0].expose
    }

    #[test]
    fn setting_expose_reports_only_real_changes() {
        let conn = crate::db::open_memory().unwrap();
        let agent = agent_node(&conn, "a");
        let vault = vault_node(&conn, "v");
        add_wire(&conn, agent, vault, WireType::Read, None).unwrap();
        let set =
            |on| set_wire_expose(&conn, agent, vault, WireType::Read, on, "op", None).unwrap();

        assert!(!set(false), "already unexposed");
        assert!(set(true));
        assert!(exposes(&conn, agent));
        assert!(!set(true), "already exposed");
        assert!(set(false));
        assert!(!exposes(&conn, agent));
    }

    #[test]
    fn expose_is_refused_where_it_means_nothing_and_on_a_missing_wire() {
        let conn = crate::db::open_memory().unwrap();
        let agent = agent_node(&conn, "a");
        let vault = vault_node(&conn, "v");
        let ctx = made(
            &conn,
            "c",
            NodeConfig::Ctx(wheel_board::CtxConfig {
                markdown: String::new(),
            }),
        );
        add_wire(&conn, agent, ctx, WireType::Read, None).unwrap();

        let refused = set_wire_expose(&conn, agent, ctx, WireType::Read, true, "op", None);
        assert!(
            matches!(
                refused,
                Err(BoardError::Wire(
                    wheel_board::WireError::NotExposable { .. }
                ))
            ),
            "{refused:?}"
        );
        assert!(!exposes(&conn, agent));
        assert!(!set_wire_expose(&conn, agent, ctx, WireType::Read, false, "op", None).unwrap());

        for (from, to) in [(agent, vault), (Uuid::new_v4(), vault)] {
            let missing = set_wire_expose(&conn, from, to, WireType::Read, true, "op", None);
            assert!(
                matches!(missing, Err(BoardError::NotFound(_))),
                "{missing:?}"
            );
        }
    }

    /// A grant makes its wire with `add_wire`, which cannot expose: nothing of
    /// the grantor's exposure travels, and a grant repeated over a wire the
    /// operator set does not change it.
    #[test]
    fn a_granted_wire_never_exposes() {
        let conn = crate::db::open_memory().unwrap();
        let grantor = agent_node(&conn, "grantor");
        let grantee = agent_node(&conn, "grantee");
        let vault = vault_node(&conn, "v");
        add_wire(&conn, grantor, vault, WireType::Read, None).unwrap();
        set_wire_expose(&conn, grantor, vault, WireType::Read, true, "op", None).unwrap();

        add_wire(&conn, grantee, vault, WireType::Read, Some(grantor)).unwrap();
        assert!(!exposes(&conn, grantee));

        add_wire(&conn, grantor, vault, WireType::Read, Some(grantee)).unwrap();
        assert!(exposes(&conn, grantor));

        // Removed and granted again, it starts unexposed.
        remove_wire(&conn, grantor, vault, WireType::Read).unwrap();
        add_wire(&conn, grantor, vault, WireType::Read, Some(grantee)).unwrap();
        assert!(!exposes(&conn, grantor));
    }

    #[test]
    fn no_insert_can_make_an_exposed_wire() {
        let conn = crate::db::open_memory().unwrap();
        let agent = agent_node(&conn, "a");
        let vault = vault_node(&conn, "v");
        for verb in ["INSERT", "INSERT OR IGNORE", "INSERT OR REPLACE"] {
            let made = conn.execute(
                &format!(
                    "{verb} INTO wires (from_id,to_id,type,created_at,expose)
                     VALUES (?1,?2,'read','',1)"
                ),
                params![agent.to_string(), vault.to_string()],
            );
            assert!(made.is_err(), "{verb}");
        }
        assert!(wires_from(&conn, agent).unwrap().is_empty());
    }

    /// An audit that cannot be written must not leave the change behind.
    #[test]
    fn a_change_and_its_event_are_written_together_or_not_at_all() {
        let conn = crate::db::open_memory().unwrap();
        let agent = agent_node(&conn, "a");
        let vault = vault_node(&conn, "v");
        add_wire(&conn, agent, vault, WireType::Read, None).unwrap();
        conn.execute_batch("DROP TABLE expose_events").unwrap();

        assert!(set_wire_expose(&conn, agent, vault, WireType::Read, true, "op", None).is_err());
        assert!(!exposes(&conn, agent));
    }

    #[test]
    fn exposed_credential_names_are_kept_and_cleared() {
        let conn = crate::db::open_memory().unwrap();
        let agent = agent_node(&conn, "a");
        let names = || agent_state(&conn, agent).unwrap().exposed_credentials;
        assert!(names().is_empty());
        set_exposed_credentials(&conn, agent, &["GH_TOKEN".into()]).unwrap();
        assert_eq!(names(), ["GH_TOKEN"]);
        set_exposed_credentials(&conn, agent, &[]).unwrap();
        assert!(names().is_empty());
    }

    /// A node carrying exposed wires, as a paste, a builder board or an
    /// imported board would hand one over.
    fn claiming(name: &str, vault: Uuid) -> Node {
        let mut node = Node::new(
            Uuid::new_v4(),
            name.parse().unwrap(),
            Position::default(),
            NodeConfig::Agent(AgentConfig::default()),
        );
        let mut wire = Wire::new(vault, WireType::Read);
        wire.expose = true;
        node.wires.push(wire);
        node
    }

    /// Every way the kernel writes a node, by name. None writes its wires.
    #[test]
    fn create_and_create_with_make_no_wire_from_a_node_that_claims_one() {
        let conn = crate::db::open_memory().unwrap();
        let vault = vault_node(&conn, "v");

        let by_create = claiming("one", vault);
        create(&conn, &by_create).unwrap();
        let by_create_with = claiming("two", vault);
        create_with(&conn, &by_create_with, &[]).unwrap();

        for id in [by_create.id, by_create_with.id] {
            assert!(wires_from(&conn, id).unwrap().is_empty());
        }
        assert!(expose_events_since(&conn, 0).unwrap().events.is_empty());
    }

    #[test]
    fn update_and_update_with_leave_an_existing_wire_unexposed() {
        let conn = crate::db::open_memory().unwrap();
        let vault = vault_node(&conn, "v");
        let node = claiming("a", vault);
        create(&conn, &node).unwrap();
        add_wire(&conn, node.id, vault, WireType::Read, None).unwrap();

        update(&conn, &node).unwrap();
        assert!(!exposes(&conn, node.id), "update");
        update_with(&conn, &node, &[]).unwrap();
        assert!(!exposes(&conn, node.id), "update_with");
        assert!(expose_events_since(&conn, 0).unwrap().events.is_empty());
    }

    /// `add_wire` serves the operator's POST, a grant, and every apply of a
    /// board that came from elsewhere.
    #[test]
    fn add_wire_makes_an_unexposed_wire_with_and_without_a_grantor() {
        let conn = crate::db::open_memory().unwrap();
        let vault = vault_node(&conn, "v");
        let operator_made = agent_node(&conn, "a");
        let granted = agent_node(&conn, "b");

        add_wire(&conn, operator_made, vault, WireType::Read, None).unwrap();
        add_wire(&conn, granted, vault, WireType::Read, Some(operator_made)).unwrap();

        assert!(!exposes(&conn, operator_made));
        assert!(!exposes(&conn, granted));
        assert!(expose_events_since(&conn, 0).unwrap().events.is_empty());
    }

    #[test]
    fn an_expose_event_records_who_changed_it_and_at_what_tier() {
        let conn = crate::db::open_memory().unwrap();
        let (agent, vault) = (agent_node(&conn, "a"), vault_node(&conn, "v"));
        add_wire(&conn, agent, vault, WireType::Read, None).unwrap();
        assert_eq!(expose_events_since(&conn, 0).unwrap().last_id, 0);

        let set =
            |on, actor, tier| set_wire_expose(&conn, agent, vault, WireType::Read, on, actor, tier);
        set(true, "user:ada", Some("owner")).unwrap();
        set(false, "user:bo", None).unwrap();

        let page = expose_events_since(&conn, 0).unwrap();
        let who: Vec<_> = page
            .events
            .iter()
            .map(|e| (e.actor.as_str(), e.tier.as_deref()))
            .collect();
        assert_eq!(who, [("user:ada", Some("owner")), ("user:bo", None)]);
        assert_eq!(page.last_id, page.events[1].id);

        // It is the highest id assigned, not the highest still held.
        conn.execute("DELETE FROM expose_events", []).unwrap();
        let emptied = expose_events_since(&conn, 0).unwrap();
        assert!(emptied.events.is_empty());
        assert_eq!(emptied.last_id, page.last_id);
    }

    fn exposed_wire(conn: &Connection, agent: &str, vault: Uuid) -> Uuid {
        let from = agent_node(conn, agent);
        add_wire(conn, from, vault, WireType::Read, None).unwrap();
        set_wire_expose(conn, from, vault, WireType::Read, true, "op", None).unwrap();
        from
    }

    /// `(from, expose, actor, tier)` of each "removed" event.
    fn removals(conn: &Connection) -> Vec<(Uuid, bool, String, Option<String>)> {
        expose_events_since(conn, 0)
            .unwrap()
            .events
            .into_iter()
            .filter(|e| e.reason == ExposeReason::Removed)
            .map(|e| (e.from, e.expose, e.actor, e.tier))
            .collect()
    }

    #[test]
    fn removing_an_exposed_wire_is_recorded_and_an_unexposed_one_is_not() {
        let conn = crate::db::open_memory().unwrap();
        let vault = vault_node(&conn, "v");
        let (a, b) = (
            exposed_wire(&conn, "a", vault),
            exposed_wire(&conn, "b", vault),
        );
        let hidden = agent_node(&conn, "c");
        add_wire(&conn, hidden, vault, WireType::Read, None).unwrap();

        assert!(remove_wire(&conn, hidden, vault, WireType::Read).unwrap());
        assert!(removals(&conn).is_empty());
        assert!(remove_wire(&conn, a, vault, WireType::Read).unwrap());
        assert!(
            remove_wire_by(&conn, b, vault, WireType::Read, "user:ada", Some("owner")).unwrap()
        );
        assert!(!remove_wire(&conn, b, vault, WireType::Read).unwrap());

        assert_eq!(
            removals(&conn),
            [
                (a, false, "system:unattributed".into(), None),
                (b, false, "user:ada".into(), Some("owner".into())),
            ]
        );
    }

    #[test]
    fn a_node_delete_records_each_exposed_wire_it_takes() {
        let conn = crate::db::open_memory().unwrap();
        let (kept, doomed) = (vault_node(&conn, "v"), vault_node(&conn, "w"));
        let a = exposed_wire(&conn, "a", kept);
        let b = exposed_wire(&conn, "b", doomed);
        let c = agent_node(&conn, "c");
        add_wire(&conn, c, doomed, WireType::Read, None).unwrap();

        // From either end: the node holding the wire, or the vault it reads.
        assert!(delete(&conn, a).unwrap());
        assert!(delete_by(&conn, doomed, "user:ada", None).unwrap());

        assert_eq!(
            removals(&conn),
            [
                (a, false, "system:cascade".into(), None),
                (b, false, "user:ada".into(), None),
            ]
        );
    }

    #[test]
    fn a_removal_that_cannot_be_recorded_does_not_happen() {
        let conn = crate::db::open_memory().unwrap();
        let vault = vault_node(&conn, "v");
        let a = exposed_wire(&conn, "a", vault);
        conn.execute_batch("DROP TABLE expose_events").unwrap();

        assert!(remove_wire(&conn, a, vault, WireType::Read).is_err());
        assert!(delete(&conn, a).is_err());
        assert!(exposes(&conn, a));
    }

    /// A reader's cursor must stay good across a restart: ids carry on, none
    /// is used twice, and a change that was rolled back leaves no hole.
    #[test]
    fn the_expose_event_cursor_survives_reopening_the_database() {
        let dir = std::env::temp_dir().join(format!("wheel-cursor-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("wheel.db");
        let ids = |events: &[ExposeEvent]| events.iter().map(|e| e.id).collect::<Vec<_>>();

        let (agent, vault, before);
        {
            let conn = crate::db::open(&path).unwrap();
            agent = agent_node(&conn, "a");
            vault = vault_node(&conn, "v");
            add_wire(&conn, agent, vault, WireType::Read, None).unwrap();
            set_wire_expose(&conn, agent, vault, WireType::Read, true, "op", None).unwrap();
            set_wire_expose(&conn, agent, vault, WireType::Read, false, "op", None).unwrap();
            before = expose_events_since(&conn, 0).unwrap().events;
        }
        let cursor = before.last().unwrap().id;

        {
            let conn = crate::db::open(&path).unwrap();
            assert_eq!(expose_events_since(&conn, 0).unwrap().events, before);
            assert!(expose_events_since(&conn, cursor)
                .unwrap()
                .events
                .is_empty());

            let tx = conn.unchecked_transaction().unwrap();
            set_wire_expose(&tx, agent, vault, WireType::Read, true, "op", None).unwrap();
            tx.rollback().unwrap();
            set_wire_expose(&conn, agent, vault, WireType::Read, true, "op", None).unwrap();
            assert_eq!(
                ids(&expose_events_since(&conn, cursor).unwrap().events),
                [cursor + 1]
            );

            // Even with the newest row gone, its id is not handed out again.
            conn.execute("DELETE FROM expose_events WHERE id = ?1", [cursor + 1])
                .unwrap();
        }

        let conn = crate::db::open(&path).unwrap();
        set_wire_expose(&conn, agent, vault, WireType::Read, false, "op", None).unwrap();
        assert_eq!(
            ids(&expose_events_since(&conn, cursor).unwrap().events),
            [cursor + 2]
        );

        drop(conn);
        std::fs::remove_dir_all(&dir).ok();
    }
}
