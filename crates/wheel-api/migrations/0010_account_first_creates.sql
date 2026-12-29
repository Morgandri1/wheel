-- Copyright Morgan Metz
-- Licensed under the PolyForm Noncommercial License 1.0.0.
-- See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

-- When each account first created a project, kept for good. An account whose first creation is
-- under a day old gets the lower new-account hourly limit, so a batch of freshly minted accounts
-- cannot saturate the host-wide limit. project_creations cannot answer this: it is pruned after a
-- day. Epoch milliseconds, as there.
CREATE TABLE IF NOT EXISTS account_first_creates (
    owner_id text   PRIMARY KEY,
    first_ms bigint NOT NULL
);

-- Accounts that already own projects are dated from their oldest live one, so an upgrade does not
-- treat every existing account as new.
INSERT INTO account_first_creates (owner_id, first_ms)
SELECT owner_id, (extract(epoch FROM min(created_at)) * 1000)::bigint
  FROM projects GROUP BY owner_id
ON CONFLICT (owner_id) DO NOTHING;
