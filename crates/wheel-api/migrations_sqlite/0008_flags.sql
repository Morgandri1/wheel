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

CREATE TABLE IF NOT EXISTS flag_push_pending (
    target     TEXT PRIMARY KEY,
    generation INTEGER NOT NULL
);
