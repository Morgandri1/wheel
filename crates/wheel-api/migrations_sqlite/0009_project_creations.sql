-- Copyright Morgan Metz
-- Licensed under the PolyForm Noncommercial License 1.0.0.
-- See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

-- ../migrations/0009_project_creations.sql translated for SQLite. The reasoning lives there.
CREATE TABLE IF NOT EXISTS project_creations (
    owner_id   TEXT    NOT NULL,
    created_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS project_creations_owner ON project_creations (owner_id, created_ms);
CREATE INDEX IF NOT EXISTS project_creations_time ON project_creations (created_ms);

CREATE TABLE IF NOT EXISTS create_limit_alerts (
    scope    TEXT    PRIMARY KEY,
    refusals INTEGER NOT NULL,
    first_ms INTEGER NOT NULL,
    last_ms  INTEGER NOT NULL
);
