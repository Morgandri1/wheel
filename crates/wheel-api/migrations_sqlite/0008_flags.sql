-- Copyright Morgan Metz
-- Licensed under the PolyForm Noncommercial License 1.0.0.
-- See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

-- The SQLite twin of migrations/0008_flags.sql; the reasoning lives there.

CREATE TABLE IF NOT EXISTS flag_host_settings (
    name       TEXT PRIMARY KEY,
    enabled    INTEGER NOT NULL,
    updated_by TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TABLE IF NOT EXISTS flag_project_settings (
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    name       TEXT NOT NULL,
    enabled    INTEGER NOT NULL,
    updated_by TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    PRIMARY KEY (project_id, name)
);

CREATE TABLE IF NOT EXISTS flag_audit (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    ts         TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    actor      TEXT NOT NULL,
    scope      TEXT NOT NULL CHECK (scope IN ('host', 'project')),
    project_id TEXT,
    flag       TEXT NOT NULL,
    from_value INTEGER,
    to_value   INTEGER,
    apply      TEXT NOT NULL CHECK (apply IN ('restart', 'live'))
);
CREATE INDEX IF NOT EXISTS flag_audit_flag_idx ON flag_audit (flag, ts);
CREATE INDEX IF NOT EXISTS flag_audit_project_idx ON flag_audit (project_id, ts);

-- The flag generation counter (docs/plans/releases-and-flags.md §2.4a): one for every layer, strictly
-- increasing, never reset. Every flag change takes the next value in the same transaction as the
-- change, and boot moves it past anything the host already holds, so a restored store cannot reuse
-- a generation the host has seen.
CREATE TABLE IF NOT EXISTS flag_counter (
    id    INTEGER PRIMARY KEY CHECK (id = 1),
    value INTEGER NOT NULL
);
INSERT INTO flag_counter (id, value) VALUES (1, 0) ON CONFLICT (id) DO NOTHING;

-- Each layer's push state. `target` is 'host' or a project id. `generation` is the counter value of
-- the last change to the layer; `pushed_generation` the highest the host acknowledged (pending
-- while it trails). `diverged_generation` is set when the host holds a newer generation than this
-- store has (a restore): the layer is then not pushed until a person chooses which side to keep.
CREATE TABLE IF NOT EXISTS flag_layers (
    target              TEXT PRIMARY KEY,
    generation          INTEGER NOT NULL,
    pushed_generation   INTEGER NOT NULL DEFAULT 0,
    diverged_generation INTEGER,
    resend              BOOLEAN NOT NULL DEFAULT 0
);
