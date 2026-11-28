-- Journal consent is independent of account lifecycle and expiring tombstones.
ALTER TABLE accounts ADD COLUMN journal_opted_out boolean NOT NULL DEFAULT false;

CREATE INDEX pd_g9_open_streams_account ON pd_g9_streams(account_id)
WHERE admitted OR NOT blocked;
