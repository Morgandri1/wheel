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

-- The flag generation counter (docs/plans/releases-and-flags.md §2.4a): one for every layer, strictly
-- increasing, never reset. Every flag change takes the next value in the same transaction as the
-- change, and boot moves it past anything the host already holds, so a restored store cannot reuse
-- a generation the host has seen.
CREATE TABLE IF NOT EXISTS flag_counter (
    id    bigint PRIMARY KEY CHECK (id = 1),
    value bigint NOT NULL
);
INSERT INTO flag_counter (id, value) VALUES (1, 0) ON CONFLICT (id) DO NOTHING;

-- Each layer's push state. `target` is 'host' or a project id. `generation` is the counter value of
-- the last change to the layer; `pushed_generation` the highest the host acknowledged (pending
-- while it trails). `diverged_generation` is set when the host holds a newer generation than this
-- store has (a restore): the layer is then not pushed until a person chooses which side to keep.
-- `resend` is set when a view shows the host holding less than it acknowledged (it lost the layer):
-- the layer is pending again until the host acknowledges a push, without moving the acknowledged
-- mark back on a view that may be stale.
CREATE TABLE IF NOT EXISTS flag_layers (
    target              text PRIMARY KEY,
    generation          bigint NOT NULL,
    pushed_generation   bigint NOT NULL DEFAULT 0,
    diverged_generation bigint,
    resend              boolean NOT NULL DEFAULT false
);
