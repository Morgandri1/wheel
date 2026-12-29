-- Wheel engine schema. One sqlite file per project at <data>/wheel.db.
-- Every statement is CREATE ... IF NOT EXISTS because migrate() runs on every
-- boot, including after a crash mid-write.

CREATE TABLE IF NOT EXISTS nodes (
    id          TEXT PRIMARY KEY NOT NULL,
    name        TEXT NOT NULL UNIQUE,
    type        TEXT NOT NULL,
    config      TEXT NOT NULL,           -- JSON: the `config` half of NodeConfig
    x           REAL NOT NULL DEFAULT 0,
    y           REAL NOT NULL DEFAULT 0,
    created_at  TEXT NOT NULL,
    updated_at  TEXT NOT NULL
) STRICT;

-- Wires are stored once, on the source. `granted_by` records the node that
-- delegated this capability (§3e grant/revoke); NULL means the operator made it.
CREATE TABLE IF NOT EXISTS wires (
    from_id     TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
    to_id       TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
    type        TEXT NOT NULL,
    granted_by  TEXT REFERENCES nodes(id) ON DELETE SET NULL,
    created_at  TEXT NOT NULL,
    PRIMARY KEY (from_id, to_id, type)
) STRICT;

CREATE INDEX IF NOT EXISTS wires_to_idx ON wires(to_id);

-- Every change of `wires.expose`, for the audit. No foreign keys: the record
-- outlives the nodes it names.
CREATE TABLE IF NOT EXISTS expose_events (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    from_id     TEXT NOT NULL,
    to_id       TEXT NOT NULL,
    expose      INTEGER NOT NULL,
    reason      TEXT NOT NULL,           -- changed | migrated
    actor       TEXT NOT NULL,
    tier        TEXT,
    at          TEXT NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS messages (
    id           TEXT PRIMARY KEY NOT NULL,
    from_kind    TEXT NOT NULL,          -- node | user | system
    from_id      TEXT,                   -- node id when from_kind = 'node'
    to_id        TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
    body         TEXT NOT NULL,
    sha256       TEXT NOT NULL,
    bytes        INTEGER NOT NULL,
    reply_to     TEXT,
    -- The Wheel principal a person asked for this on behalf of, when one did. Only ever written
    -- from the control plane: an agent on the node-token plane cannot assert an actor, and public
    -- ingress has none. See crates/wheel-engine/src/api/actor.rs.
    on_behalf_of TEXT,
    state        TEXT NOT NULL,          -- queued | delivered | consumed
    is_error     INTEGER NOT NULL DEFAULT 0,
    last_error   TEXT,
    created_at   TEXT NOT NULL,
    delivered_at TEXT,
    consumed_at  TEXT
) STRICT;

-- The delivery loop's hot query: the next queued message for an agent, user
-- lane first, then oldest.
CREATE INDEX IF NOT EXISTS messages_queue_idx
    ON messages(to_id, state, from_kind, created_at);

CREATE TABLE IF NOT EXISTS agent_state (
    node_id       TEXT PRIMARY KEY NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
    status        TEXT NOT NULL,
    session_id    TEXT,
    last_activity TEXT,
    last_error    TEXT,
    hosted_on     TEXT,                  -- NULL = unhosted, a loud state
    turns         INTEGER NOT NULL DEFAULT 0,
    usd           REAL NOT NULL DEFAULT 0
) STRICT;

-- Per-node capability tokens. Only the HASH is stored: reading this database
-- must not yield a usable credential. Rotated on every agent start.
CREATE TABLE IF NOT EXISTS node_tokens (
    token_hash TEXT PRIMARY KEY NOT NULL,
    node_id    TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
    created_at TEXT NOT NULL
) STRICT;

CREATE INDEX IF NOT EXISTS node_tokens_node_idx ON node_tokens(node_id);

CREATE TABLE IF NOT EXISTS logs (
    node_id TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
    seq     INTEGER NOT NULL,
    stream  TEXT NOT NULL,               -- stdout | stderr | engine | transcript
    at      TEXT NOT NULL,
    text    TEXT NOT NULL,
    PRIMARY KEY (node_id, seq)
) STRICT;

CREATE TABLE IF NOT EXISTS vault_values (
    node_id    TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
    key        TEXT NOT NULL,
    ciphertext BLOB NOT NULL,
    nonce      BLOB NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (node_id, key)
) STRICT;

-- A node's own provider login, held by the engine so the node's files never do.
CREATE TABLE IF NOT EXISTS native_logins (
    node_id    TEXT PRIMARY KEY NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
    kind       TEXT NOT NULL,            -- api_key | oauth_token | session
    ciphertext BLOB NOT NULL,
    nonce      BLOB NOT NULL,
    expires_at TEXT,
    updated_at TEXT NOT NULL,
    handed_back INTEGER NOT NULL DEFAULT 0  -- an export began writing it out
) STRICT;

CREATE TABLE IF NOT EXISTS chest_index (
    node_id     TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
    key         TEXT NOT NULL,
    bytes       INTEGER NOT NULL,
    modified_at TEXT NOT NULL,
    PRIMARY KEY (node_id, key)
) STRICT;
