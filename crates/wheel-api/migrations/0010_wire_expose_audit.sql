-- Copyright Morgan Metz
-- Licensed under the PolyForm Noncommercial License 1.0.0.
-- See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

-- Task 31 (docs/plans/vault-secrets-stay-local.md §4): every change of a vault wire's `expose`,
-- pulled from each project's engine (`GET /v1/wires/expose-events?since=`) into the API's store.
--
-- The engine is the source of truth; this is the durable, user-readable copy. No foreign key on
-- project_id: the audit outlives the project. The key is the event's identity, not its id alone: if
-- the engine's database is restored from a backup, its ids are reused for new events, and those
-- differ in `at` (or in the wire), so they are kept as new rows while a re-pulled pre-backup event
-- is recognised as one already recorded.
CREATE TABLE IF NOT EXISTS wire_expose_audit (
    project_id  text    NOT NULL,
    event_id    bigint  NOT NULL,
    at          text    NOT NULL,
    from_id     text    NOT NULL,
    to_id       text    NOT NULL,
    expose      boolean NOT NULL,
    reason      text    NOT NULL,
    actor       text    NOT NULL,
    tier        text,
    recorded_ms bigint  NOT NULL,
    PRIMARY KEY (project_id, event_id, at, from_id, to_id)
);
CREATE INDEX IF NOT EXISTS wire_expose_audit_recent ON wire_expose_audit (project_id, recorded_ms);

-- Where each project's pull stands: the engine's last_id as of the last successful pull.
CREATE TABLE IF NOT EXISTS wire_expose_cursors (
    project_id text   PRIMARY KEY,
    last_id    bigint NOT NULL
);
