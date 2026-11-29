WITH config AS (
    SELECT coalesce($1::timestamptz, statement_timestamp()) AS as_of,
           make_interval(hours => $2) AS hold
), awaiting_payment AS (
    -- A window can also be created for an automatically funded auction.
    SELECT p.*, l.ends_at, p.price - least(p.price, p.original_reserve) AS due
    FROM bazaar_auction_payment_windows p
    JOIN bazaar_listings l ON l.id = p.listing_id
    CROSS JOIN config cfg
    WHERE l.state = 'active' AND l.ends_at <= cfg.as_of AND cfg.as_of < p.deadline
), events (kind, event_key, account_id, occurred_at, listing_id, amount, deadline) AS (
    SELECT 'auction-payment-due', listing_id::text, buyer, ends_at, listing_id, due, deadline
    FROM awaiting_payment
    UNION ALL
    SELECT 'auction-payment-reminder', listing_id::text, buyer, deadline - interval '24 hours',
           listing_id, due, deadline
    FROM awaiting_payment, config
    WHERE deadline <= as_of + interval '24 hours'
    UNION ALL
    SELECT 'auction-reserve-forfeited', a.listing_id::text, p.buyer, a.created_at,
           a.listing_id, a.forfeited, NULL
    FROM bazaar_auction_annulments a
    JOIN bazaar_auction_payment_windows p USING (listing_id)
    UNION ALL
    SELECT CASE WHEN a.refund_operation IS NULL THEN 'auction-no-deposit'
                ELSE 'auction-deposit-refunded' END,
           a.listing_id::text, l.owner, a.created_at, a.listing_id, refund.amount, NULL
    FROM bazaar_auction_annulments a
    JOIN bazaar_listings l ON l.id = a.listing_id
    LEFT JOIN wallet_operations refund ON refund.id = a.refund_operation
    UNION ALL
    SELECT 'recovery-hold-started', c.event_key, c.account_id, c.changed_at,
           NULL, NULL, c.changed_at + cfg.hold
    FROM wallet_credential_changes c, config cfg
    WHERE c.changed_at <= cfg.as_of AND c.changed_at > cfg.as_of - cfg.hold
    UNION ALL
    SELECT CASE a.action
             WHEN 'wallet.outgoing_frozen' THEN 'outgoing-frozen'
             WHEN 'wallet.outgoing_unfrozen' THEN 'outgoing-unfrozen'
             WHEN 'wallet.recovery_hold_lifted' THEN 'recovery-hold-lifted'
           END,
           a.id::text, target.id, a.created_at, NULL, NULL, NULL
    FROM audit_log a
    JOIN accounts target
      ON target.id = CASE WHEN pg_input_is_valid(a.target, 'uuid') THEN a.target::uuid END
    CROSS JOIN config cfg
    WHERE a.action = 'wallet.outgoing_frozen'
       OR (a.action = 'wallet.outgoing_unfrozen'
           AND a.before->>'unfrozen_at' IS NULL AND a.after->>'unfrozen_at' IS NOT NULL)
       OR (a.action = 'wallet.recovery_hold_lifted'
           AND a.after->'credential_events_lifted' > '0'::jsonb
           AND EXISTS (
               SELECT FROM wallet_credential_changes c
               JOIN wallet_lifted_credential_events lifted USING (account_id, event_key)
               WHERE c.account_id = target.id AND c.changed_at <= a.created_at
                 AND c.changed_at > a.created_at - cfg.hold
           ))
), candidates AS (
    SELECT e.*,
           -- Keep the delivery identity in email_outbox after the queue prunes its job.
           left(encode(sha256(convert_to(
               concat_ws(':', 'oteryn-notify-money-v1', e.kind, e.event_key, e.account_id), 'UTF8'
           )), 'hex'), 32)::uuid AS mail_id
    FROM events e
)
SELECT c.mail_id, c.kind, c.account_id, a.email, coalesce(a.mail_locale, a.locale),
       c.listing_id, c.amount,
       to_char(c.deadline AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS "UTC"')
FROM candidates c
JOIN accounts a ON a.id = c.account_id
WHERE a.status = 'active' AND a.email_verified_at IS NOT NULL
  AND NOT EXISTS (SELECT FROM email_outbox m WHERE m.id = c.mail_id)
ORDER BY c.occurred_at, c.mail_id
LIMIT 100
