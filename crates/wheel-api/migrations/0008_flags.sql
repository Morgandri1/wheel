-- Copyright Morgan Metz
-- Licensed under the PolyForm Noncommercial License 1.0.0.
-- See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

-- Feature-flag settings saved through the UI (docs/plans/releases-and-flags.md §2.4).
--
-- `name` is text, not an enum: a row may name a flag this binary does not know (written by a newer
-- one before a downgrade, or since retired). Resolution ignores such a row with a warning; it is
-- never fatal and never deleted by reading it.

-- Host-wide settings, written only by the deployment operator.
CREATE TABLE IF NOT EXISTS flag_host_settings (
    name       text PRIMARY KEY,
    enabled    boolean NOT NULL,
    updated_by text NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now()
);

-- Per-project settings, written only by the project's owner tier, in the narrow form.
CREATE TABLE IF NOT EXISTS flag_project_settings (
    project_id uuid NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    name       text NOT NULL,
    enabled    boolean NOT NULL,
    updated_by text NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (project_id, name)
);

-- Every change, from either path. No foreign key on project_id: the record of what was changed
-- outlives the project it was changed on. `from_value`/`to_value` are NULL for "unset".
CREATE TABLE IF NOT EXISTS flag_audit (
    id         bigserial PRIMARY KEY,
    ts         timestamptz NOT NULL DEFAULT now(),
    actor      text NOT NULL,
    scope      text NOT NULL CHECK (scope IN ('host', 'project')),
    project_id uuid,
    flag       text NOT NULL,
    from_value boolean,
    to_value   boolean,
    apply      text NOT NULL CHECK (apply IN ('restart', 'live'))
);
CREATE INDEX IF NOT EXISTS flag_audit_flag_idx ON flag_audit (flag, ts);
CREATE INDEX IF NOT EXISTS flag_audit_project_idx ON flag_audit (project_id, ts);

-- Pushes to the host not yet known to have landed. `target` is 'host' or a project id. Every write
-- bumps `generation`; a push clears its row only if no write happened since it read what it sent,
-- so two replicas pushing out of order still end with the latest state on the host.
CREATE TABLE IF NOT EXISTS flag_push_pending (
    target     text PRIMARY KEY,
    generation bigint NOT NULL
);
