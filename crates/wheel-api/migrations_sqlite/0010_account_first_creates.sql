-- Copyright Morgan Metz
-- Licensed under the PolyForm Noncommercial License 1.0.0.
-- See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

-- ../migrations/0010_account_first_creates.sql translated for SQLite. The reasoning lives there.
CREATE TABLE IF NOT EXISTS account_first_creates (
    owner_id TEXT    PRIMARY KEY,
    first_ms INTEGER NOT NULL
);

INSERT INTO account_first_creates (owner_id, first_ms)
-- min over julianday, not over the TEXT (a lexical min could pick a later row stored in another
-- format). A timestamp SQLite cannot read dates the account as new rather than failing boot.
SELECT owner_id,
       COALESCE(CAST(round((min(julianday(created_at)) - 2440587.5) * 86400000) AS INTEGER),
                CAST(round((julianday('now') - 2440587.5) * 86400000) AS INTEGER))
  FROM projects GROUP BY owner_id
ON CONFLICT (owner_id) DO NOTHING;
