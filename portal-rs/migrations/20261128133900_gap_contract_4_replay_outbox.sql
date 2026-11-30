-- Track the end of each gap-derived command independently of its receipt.
-- Explicitly enqueued intents retain their existing storage and exchange semantics.
ALTER TABLE pd_g9_commands ADD COLUMN replay_through numeric(20,0);

CREATE UNIQUE INDEX pd_g9_commands_replay_through
    ON pd_g9_commands (source_authority, account_id, stream_generation, replay_through)
    WHERE replay_through IS NOT NULL;
