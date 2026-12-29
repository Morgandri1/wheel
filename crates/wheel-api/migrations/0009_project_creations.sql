-- Copyright Morgan Metz
-- Licensed under the PolyForm Noncommercial License 1.0.0.
-- See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

-- Project-creation rate limits. Every successful create leaves a row here, and deleting the project
-- does NOT remove it: each create permanently uses a uid block on the host, so churn (create, delete,
-- repeat) must count. Times are epoch milliseconds so both backends compare them the same way.
-- Rows older than a day are pruned by the create path; no limit looks further back.
CREATE TABLE IF NOT EXISTS project_creations (
    owner_id   text   NOT NULL,
    created_ms bigint NOT NULL
);
CREATE INDEX IF NOT EXISTS project_creations_owner ON project_creations (owner_id, created_ms);
CREATE INDEX IF NOT EXISTS project_creations_time ON project_creations (created_ms);

-- One row per limit, constant size whatever an attacker sends: how often the host-wide limit has
-- refused a create, for the operator's admin view.
CREATE TABLE IF NOT EXISTS create_limit_alerts (
    scope     text   PRIMARY KEY,
    refusals  bigint NOT NULL,
    first_ms  bigint NOT NULL,
    last_ms   bigint NOT NULL
);
