ALTER TABLE account_email_changes
    DROP CONSTRAINT account_email_changes_backup_history,
    DROP CONSTRAINT account_email_changes_check2,
    ADD CONSTRAINT account_email_changes_backup_history CHECK (
        (previous_backup_email IS NULL) = (previous_backup_verified_at IS NULL)
    ),
    ADD CONSTRAINT account_email_changes_retry_binding CHECK (
        (retry_key_fingerprint IS NULL AND retry_generation IS NULL AND retry_until IS NULL)
        OR (immediate AND retry_key_fingerprint IS NOT NULL
            AND octet_length(retry_key_fingerprint) = 32
            AND retry_generation IS NOT NULL AND retry_generation > 0 AND retry_until IS NOT NULL)
    ),
    ADD COLUMN recovery_retries integer NOT NULL DEFAULT 0
        CHECK (recovery_retries BETWEEN 0 AND 3);

ALTER TABLE account_email_change_mail
    ADD COLUMN recovery_attempt integer NOT NULL DEFAULT 0
        CHECK (recovery_attempt BETWEEN 0 AND 3);

-- Consumption, delivery enqueue and the account generation update used the
-- same transaction timestamp. Backfill only when those facts still agree.
UPDATE account_email_changes c
SET recovery_key_used_at=k.used_at,
    recovery_retry_until=c.revert_until,
    retry_key_fingerprint=sha256(convert_to(k.key_hash,'UTF8')),
    retry_generation=a.native_security_generation,
    retry_until=c.revert_until
FROM accounts a JOIN account_recovery_keys k ON a.id=k.account_id
WHERE c.account_id=a.id AND c.old_email=a.email AND c.immediate
  AND c.applied_at IS NULL AND c.cancelled_at IS NULL AND c.reverted_at IS NULL
  AND c.confirmed_at IS NULL AND c.revert_until>clock_timestamp()
  AND c.retry_key_fingerprint IS NULL
  AND (c.recovery_key_used_at IS NULL OR c.recovery_key_used_at=k.used_at)
  AND k.confirmed_at IS NOT NULL AND k.revoked_at IS NULL AND k.used_at=a.updated_at
  AND EXISTS (
      SELECT FROM account_email_change_mail m
      WHERE m.change_id=c.id AND m.recipient=c.new_email AND m.created_at=k.used_at
  );

-- A prior backup installation proves the displaced verification only if it
-- survived through the replacement. A primary swap/revert makes legacy
-- backup state ambiguous, so leave those predecessors unknown.
WITH predecessors AS (
    SELECT newer.id, older.new_email, older.applied_at
    FROM account_email_changes newer
    CROSS JOIN LATERAL (
        SELECT earlier.new_email, earlier.confirmed_at, earlier.applied_at, earlier.reverted_at
        FROM account_email_changes earlier
        WHERE earlier.account_id = newer.account_id AND earlier.kind = 'backup'
          AND earlier.applied_at < newer.applied_at
        ORDER BY earlier.applied_at DESC, earlier.id DESC
        LIMIT 1
    ) older
    WHERE newer.kind = 'backup' AND newer.confirmed_at IS NOT NULL
      AND (newer.revert_until > clock_timestamp()
           OR newer.applied_at > clock_timestamp() - interval '30 days')
      AND older.confirmed_at IS NOT NULL AND older.reverted_at IS NULL
      AND NOT EXISTS (
          SELECT FROM account_email_changes primary_change
          WHERE primary_change.account_id = newer.account_id AND primary_change.kind = 'primary'
            AND (primary_change.applied_at BETWEEN older.applied_at AND newer.applied_at
                 OR (primary_change.reverted_at IS NOT NULL
                     AND primary_change.applied_at <= newer.applied_at
                     AND primary_change.revert_until >= older.applied_at))
      )
)
UPDATE account_email_changes c
SET previous_backup_email = p.new_email, previous_backup_verified_at = p.applied_at
FROM predecessors p WHERE c.id = p.id AND c.previous_backup_email IS NULL;
