-- Copyright Morgan Metz
-- Licensed under the PolyForm Noncommercial License 1.0.0.
-- See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

-- ../migrations/0010_wire_expose_audit.sql translated for SQLite. The reasoning lives there.
CREATE TABLE IF NOT EXISTS wire_expose_audit (
    project_id  TEXT    NOT NULL,
    event_id    INTEGER NOT NULL,
    at          TEXT    NOT NULL,
    from_id     TEXT    NOT NULL,
    to_id       TEXT    NOT NULL,
    expose      BOOLEAN NOT NULL,
    reason      TEXT    NOT NULL,
    actor       TEXT    NOT NULL,
    tier        TEXT,
    recorded_ms INTEGER NOT NULL,
    PRIMARY KEY (project_id, event_id, at, from_id, to_id)
);
CREATE INDEX IF NOT EXISTS wire_expose_audit_recent ON wire_expose_audit (project_id, recorded_ms);

CREATE TABLE IF NOT EXISTS wire_expose_cursors (
    project_id TEXT    PRIMARY KEY,
    last_id    INTEGER NOT NULL
);
