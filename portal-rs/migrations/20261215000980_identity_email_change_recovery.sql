ALTER TABLE account_email_changes
    ADD COLUMN recovery_key_used_at timestamptz,
    ADD COLUMN recovery_retries integer NOT NULL DEFAULT 0
        CHECK (recovery_retries BETWEEN 0 AND 3),
    ADD COLUMN prior_backup_email text,
    ADD COLUMN prior_backup_verified_at timestamptz,
    ADD CHECK ((prior_backup_email IS NULL) = (prior_backup_verified_at IS NULL));

ALTER TABLE account_email_change_mail
    ADD COLUMN purpose text CHECK (purpose IN ('confirm', 'revert')),
    ADD COLUMN recovery_attempt integer NOT NULL DEFAULT 0
        CHECK (recovery_attempt BETWEEN 0 AND 3);

-- Legacy recovery requests consumed the key and enqueued mail in the same
-- transaction. Mail's default created_at and the key's used_at both used now().
UPDATE account_email_changes c
SET recovery_key_used_at = k.used_at
FROM account_recovery_keys k
WHERE c.account_id = k.account_id AND c.immediate
  AND c.applied_at IS NULL AND c.cancelled_at IS NULL AND c.reverted_at IS NULL
  AND c.revert_until > clock_timestamp()
  AND k.confirmed_at IS NOT NULL AND k.used_at IS NOT NULL AND k.revoked_at IS NULL
  AND EXISTS (SELECT FROM account_email_change_mail m
              WHERE m.change_id = c.id AND m.recipient = c.new_email AND m.created_at = k.used_at);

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
SET prior_backup_email = p.new_email, prior_backup_verified_at = p.applied_at
FROM predecessors p WHERE c.id = p.id;
