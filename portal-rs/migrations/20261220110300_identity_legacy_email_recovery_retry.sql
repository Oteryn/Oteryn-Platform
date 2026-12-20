-- Serialize the backfill with credential writers in their account-first order.
-- The lock is held only for this short transaction: the backfill touches only
-- unconfirmed immediate address changes still inside their revert window.
LOCK TABLE accounts IN EXCLUSIVE MODE;

-- Older binaries recognize only the key-only fingerprint. Keep the restricted
-- proof unusable by those binaries, including after the proposal is renewed.
CREATE FUNCTION identity_email_recovery_target_fingerprint(key_digest text, target text)
RETURNS bytea LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE AS $$
    SELECT sha256(convert_to('legacy-email-retry:' || key_digest || ':' || target, 'UTF8'))
$$;

-- Proposals written before retry binding did not record the retry fields.
-- Give a consumed key authority to renew only the exact address authorized in
-- its transaction. The proposal itself may be stamped with clock_timestamp(),
-- but its confirmation mail, key use and generation fence use now().
UPDATE account_email_changes c
SET retry_key_fingerprint = identity_email_recovery_target_fingerprint(k.key_hash, c.new_email),
    retry_generation = r.native_security_generation,
    retry_until = c.revert_until,
    recovery_key_used_at = k.used_at,
    recovery_retry_until = coalesce(c.recovery_retry_until, c.revert_until)
FROM accounts a
JOIN account_recovery_keys k ON k.account_id = a.id
JOIN identity_security_revocations r ON r.account_id = a.id
    AND r.native_security_generation = a.native_security_generation
    AND r.created_at = k.used_at
    AND r.cause = 2
WHERE c.account_id = a.id
    AND a.status = 'active' AND a.email_verified_at IS NOT NULL
    AND c.kind = 'primary' AND c.immediate AND c.old_email = a.email
    AND c.confirmed_at IS NULL AND c.applied_at IS NULL
    AND c.cancelled_at IS NULL AND c.reverted_at IS NULL
    AND c.retry_key_fingerprint IS NULL AND c.revert_until > statement_timestamp()
    AND (c.recovery_key_used_at IS NULL OR c.recovery_key_used_at = k.used_at)
    AND k.confirmed_at IS NOT NULL AND k.used_at IS NOT NULL AND k.revoked_at IS NULL
    AND EXISTS (
        SELECT FROM account_recovery_key_events e
        WHERE e.account_id = a.id AND e.kind = 'used' AND e.created_at = k.used_at
    )
    AND EXISTS (
        SELECT FROM account_email_change_mail m
        WHERE m.change_id = c.id AND m.recipient = c.new_email AND m.created_at = k.used_at
    );
