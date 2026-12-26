WITH owned_listings AS (
    SELECT * FROM bazaar_listings WHERE owner = $1 AND ($2::uuid IS NULL OR id = $2)
), listing_changes AS (
    -- Private proxy maximum updates leave all four public listing fields unchanged.
    SELECT a.row_id, max(a.created_at) AS updated_at
    FROM bazaar_audit a JOIN owned_listings l ON l.id = a.row_id
    WHERE a.relation_name = 'bazaar_listings' AND a.before_row IS NOT NULL
      AND (a.before_row->'state', a.before_row->'price', a.before_row->'ends_at', a.before_row->'accept_offers')
          IS DISTINCT FROM
          (a.after_row->'state', a.after_row->'price', a.after_row->'ends_at', a.after_row->'accept_offers')
    GROUP BY a.row_id
), settlements AS (
    SELECT id, listing_id, buyer, currency::text AS currency, amount, completed_at, updated_at
    FROM bazaar_settlements
    WHERE (buyer = $1 OR seller = $1) AND ($2 IS NULL OR listing_id = $2)
    UNION ALL
    SELECT id, listing_id, buyer, 'gold', gross_amount, completed_at, NULL
    FROM bazaar_authority_gold_sales
    WHERE (buyer = $1 OR seller = $1) AND ($2 IS NULL OR listing_id = $2)
), auction_funding AS (
    SELECT l.id AS listing_id, coalesce(p.buyer, f.buyer, purchase.payer_account_id) AS buyer,
           CASE WHEN n.listing_id IS NOT NULL THEN 'payment-annulled'
                WHEN v.listing_id IS NOT NULL THEN 'funding-reversal'
                WHEN f.listing_id IS NOT NULL THEN 'funding-failed'
                WHEN l.state = 'active' AND p.listing_id IS NOT NULL
                     AND NOT coalesce(a.cancel_requested, false)
                    THEN CASE WHEN p.deadline <= statement_timestamp() THEN 'payment-expired'
                              ELSE 'payment-awaiting' END
           END AS state,
           CASE WHEN n.listing_id IS NOT NULL THEN n.created_at
                -- A reversal awaiting reconciliation may have only a durable wait.
                WHEN v.listing_id IS NOT NULL THEN coalesce(reversal.created_at, (
                    SELECT max(w.created_at) FROM bazaar_reversal_waits w WHERE w.order_id = v.order_id
                ), l.updated_at)
                WHEN f.listing_id IS NOT NULL THEN f.created_at
                WHEN p.deadline <= statement_timestamp() THEN p.deadline
                -- The window's forfeit key is minted as UUIDv7 when the window opens.
                ELSE coalesce(uuid_extract_timestamp(p.forfeit_key), l.ends_at)
           END AS updated_at
    FROM bazaar_listings l
    LEFT JOIN bazaar_authority_assets a ON a.listing_id = l.id
    LEFT JOIN bazaar_auction_payment_windows p ON p.listing_id = l.id
    LEFT JOIN bazaar_auction_funding_failures f ON f.listing_id = l.id
    LEFT JOIN bazaar_auction_annulments n ON n.listing_id = l.id
    LEFT JOIN bazaar_funding_reversals v ON v.listing_id = l.id
    LEFT JOIN coin_purchase_orders purchase ON purchase.id = v.order_id
    LEFT JOIN coin_purchase_reversals reversal ON reversal.order_id = v.order_id
    WHERE ($2 IS NULL OR l.id = $2)
      AND (p.listing_id IS NOT NULL OR f.listing_id IS NOT NULL OR v.listing_id IS NOT NULL)
      AND (l.owner = $1 OR $1 IN (p.buyer, f.buyer, purchase.payer_account_id))
), legacy_settlement_expiries AS (
    -- Reconcile the old marker even when the live Game worker is unavailable.
    SELECT s.listing_id, s.id AS sale_id
    FROM settlements s
    JOIN bazaar_listings l ON l.id=s.listing_id AND l.kind='character'
        AND l.state='awaiting_delivery' AND l.currency::text=s.currency
    JOIN bazaar_authority_assets a ON a.listing_id=l.id
        AND a.refusal_code='CHAR_CMD_INTENT_EXPIRED'
    JOIN LATERAL (
        SELECT t.operation_id, t.intent_digest, t.intent, t.projection_epoch, t.recovery_generation
        FROM bazaar_current_transfers t
        WHERE t.listing_id=l.id AND t.purpose='BAZAAR_SETTLEMENT'
        ORDER BY t.source_revision DESC LIMIT 1
    ) transfer ON true
    JOIN LATERAL (
        SELECT o.operation_id, o.intent, o.binding_digest
        FROM bazaar_game_outbox o
        WHERE o.listing_id=l.id AND o.command='BindBazaarCharacterTransfer'
            AND o.intent::jsonb->>'transfer_operation_id'=transfer.operation_id::text
        ORDER BY o.source_revision DESC LIMIT 1
    ) bind ON true
    JOIN bazaar_authority_receipts r ON r.operation_id=bind.operation_id
    JOIN bazaar_game_issuer issuer ON issuer.singleton AND issuer.recovery_generation=r.recovery_generation
    WHERE s.completed_at IS NULL AND r.outcome='REJECTED'
        AND r.receipt::jsonb->>'result_code'=a.refusal_code
        AND bind.intent::jsonb->>'purpose'='BAZAAR_SETTLEMENT'
        AND bind.intent::jsonb->>'listing_id'=l.id::text
        AND bind.intent::jsonb->>'sale_id'=s.id::text
        AND bind.intent::jsonb->>'transfer_binding_digest'=transfer.intent_digest
        AND transfer.projection_epoch<=issuer.projection_epoch
        AND transfer.recovery_generation<=issuer.recovery_generation
        AND transfer.intent_digest=encode(sha256(convert_to(transfer.intent,'UTF8')),'hex')
        AND r.intent_digest=bind.binding_digest
        AND bind.binding_digest=encode(sha256(convert_to(bind.intent,'UTF8')),'hex')
        AND r.receipt_digest=encode(sha256(convert_to(r.receipt,'UTF8')),'hex')
        AND EXISTS (SELECT 1 FROM bazaar_command_receipt_heads h
                    WHERE h.operation_id=r.operation_id AND h.audited_generation=r.recovery_generation)
        AND NOT EXISTS (SELECT 1 FROM character_commands c WHERE c.id=transfer.operation_id)
        AND NOT EXISTS (SELECT 1 FROM character_restore_notices n
                        WHERE n.new_recovery_generation>lpad(issuer.recovery_generation::text,20,'0'))
        AND NOT EXISTS (SELECT 1 FROM bazaar_game_outbox o WHERE o.listing_id=l.id
                        AND (o.command='ReturnBazaarItem' OR (o.command='BindBazaarCharacterTransfer'
                             AND o.intent::jsonb->>'purpose'='BAZAAR_ESCROW_RETURN')))
), own_auctions AS (
    SELECT listing_id FROM bazaar_bids
    WHERE account = $1 AND ($2 IS NULL OR listing_id = $2)
    UNION
    SELECT listing_id FROM bazaar_authority_gold_bids
    WHERE buyer = $1 AND ($2 IS NULL OR listing_id = $2)
), bid_standing AS (
    -- The bidder's place in an auction. The leader's identity and maximum stay private.
    -- Only the payer learns that funding failed; everyone else sees a closed auction
    -- being settled until the listing itself ends.
    SELECT l.id AS listing_id,
           CASE WHEN l.state IN ('cancelled', 'expired', 'annulled') THEN 'bid_closed'
                WHEN l.state = 'active'
                     AND funding.state IN ('payment-annulled', 'funding-failed', 'funding-reversal')
                    THEN 'bid_closed'
                -- A reversed payment leaves a matched sale open until it is resolved.
                WHEN l.state IN ('matched', 'awaiting_delivery') AND funding.state = 'funding-reversal'
                    THEN 'bid_settling'
                WHEN l.state = 'active' AND coalesce(a.cancel_requested, false) THEN 'bid_settling'
                -- A held listing neither takes bids nor settles.
                WHEN l.state = 'active' AND (h.listing_id IS NOT NULL
                        OR (l.kind = 'item' AND bazaar_item_restricted(l.id, l.price)))
                    THEN 'suspended'
                WHEN l.state = 'active' AND (l.ends_at <= statement_timestamp()
                        OR EXISTS (SELECT 1 FROM bazaar_auction_payment_windows w
                                   WHERE w.listing_id = l.id))
                    THEN 'bid_settling'
                WHEN l.leader IS NULL THEN NULL
                WHEN l.state = 'active'
                    THEN CASE WHEN l.leader = $1 THEN 'bid_leading' ELSE 'bid_outbid' END
                WHEN l.state IN ('matched', 'awaiting_delivery', 'completed')
                    THEN CASE WHEN l.leader = $1 THEN 'bid_won' ELSE 'bid_lost' END
           END AS standing
    FROM own_auctions own
    JOIN bazaar_listings l ON l.id = own.listing_id
    LEFT JOIN bazaar_authority_assets a ON a.listing_id = l.id
    LEFT JOIN bazaar_moderation_holds h ON h.listing_id = l.id
    LEFT JOIN auction_funding funding ON funding.listing_id = l.id AND funding.buyer = $1
    WHERE l.form = 'auction'
), activity AS (
    SELECT 0 AS section, l.id, l.id AS listing, l.kind::text AS kind,
           l.currency::text AS currency, l.price AS amount,
           CASE WHEN a.refusal_code IS NOT NULL AND NOT EXISTS (
                    SELECT 1 FROM legacy_settlement_expiries expiry WHERE expiry.listing_id=l.id
                ) THEN 'refused'
                WHEN funding.state IN ('payment-annulled', 'funding-failed', 'funding-reversal')
                     AND l.state <> 'completed' THEN funding.state
                WHEN a.cancel_requested AND l.state NOT IN ('completed', 'cancelled', 'expired')
                    THEN 'cancel_requested'
                WHEN h.listing_id IS NOT NULL AND l.state IN ('draft', 'active')
                    THEN 'suspended'
                WHEN l.kind = 'item' AND l.state = 'active'
                     AND bazaar_item_restricted(l.id, l.price) THEN 'suspended'
                WHEN l.state = 'active' THEN coalesce(funding.state, l.state::text)
                ELSE l.state::text END AS state,
           greatest(l.created_at, change.updated_at, h.updated_at,
               CASE WHEN funding.state IS NOT NULL AND l.state <> 'completed' THEN funding.updated_at END,
               CASE WHEN a.cancel_requested AND l.state NOT IN ('completed', 'cancelled', 'expired')
                    THEN (
                        SELECT max(r.created_at)
                        FROM bazaar_authority_browser_requests r
                        WHERE r.listing_id = l.id AND r.actor = l.owner AND r.action = 'cancel'
                    )
               END) AS updated_at,
           NULL::text AS standing
    FROM owned_listings l
    LEFT JOIN listing_changes change ON change.row_id = l.id
    LEFT JOIN bazaar_authority_assets a ON a.listing_id = l.id
    LEFT JOIN bazaar_moderation_holds h ON h.listing_id = l.id
    LEFT JOIN auction_funding funding ON funding.listing_id = l.id
    UNION ALL
    SELECT 1, b.id, l.id, l.kind::text, l.currency::text, b.maximum,
           'recorded', b.created_at, standing.standing
    FROM bazaar_bids b JOIN bazaar_listings l ON l.id = b.listing_id
    LEFT JOIN bid_standing standing ON standing.listing_id = l.id
    WHERE b.account = $1 AND ($2 IS NULL OR b.listing_id = $2)
    AND NOT EXISTS (
        SELECT 1 FROM bazaar_authority_gold_bids g
        WHERE g.listing_id = b.listing_id AND g.buyer = b.account
        AND g.request_id::text = b.idempotency_key
    )
    UNION ALL
    SELECT 1, g.request_id, l.id, l.kind::text, l.currency::text, g.maximum,
           -- Release work can belong to the previous leader. Show only this bidder's decision.
           CASE WHEN g.phase = 'releasing'
                    THEN CASE WHEN g.release_accepted THEN 'accepted' ELSE 'refused' END
                ELSE g.phase END,
           CASE WHEN g.phase = 'pending' THEN h.created_at
                ELSE coalesce(b.created_at, hold_receipt.created_at, h.created_at) END,
           -- A pending or refused bid never took part.
           CASE WHEN g.phase = 'accepted' OR (g.phase = 'releasing' AND g.release_accepted)
                THEN standing.standing END
    FROM bazaar_authority_gold_bids g JOIN bazaar_listings l ON l.id = g.listing_id
    LEFT JOIN bid_standing standing ON standing.listing_id = l.id
    JOIN bazaar_game_outbox h ON h.operation_id = g.hold_operation_id
    LEFT JOIN bazaar_bids b ON b.listing_id = g.listing_id
        AND b.account = g.buyer AND b.idempotency_key = g.request_id::text
    LEFT JOIN LATERAL (
        SELECT min(r.created_at) AS created_at
        FROM bazaar_authority_receipts r WHERE r.operation_id = g.hold_operation_id
    ) hold_receipt ON g.phase <> 'pending' AND b.id IS NULL
    WHERE g.buyer = $1 AND ($2 IS NULL OR g.listing_id = $2)
    UNION ALL
    SELECT 2, s.id, l.id, l.kind::text, s.currency, s.amount,
           CASE WHEN s.completed_at IS NOT NULL THEN 'settlement_completed'
                WHEN funding.state = 'funding-reversal' THEN funding.state
                WHEN l.state = 'cancelled' THEN 'settlement_cancelled'
                WHEN refusal.command = 'PayoutBazaarGold' THEN 'settlement_payout_refused'
                WHEN l.state = 'awaiting_delivery'
                     AND (refusal.command IS NOT NULL
                          OR (a.refusal_code IS NOT NULL AND expiry.sale_id IS NULL))
                    THEN 'settlement_refused'
                ELSE 'settlement_pending' END,
           greatest(s.updated_at, s.completed_at, l.updated_at, refusal.updated_at,
                    CASE WHEN s.completed_at IS NULL AND funding.state = 'funding-reversal'
                         THEN funding.updated_at END),
           NULL
    FROM settlements s JOIN bazaar_listings l ON l.id = s.listing_id
    LEFT JOIN bazaar_authority_assets a ON a.listing_id = s.listing_id
    LEFT JOIN legacy_settlement_expiries expiry ON expiry.sale_id = s.id AND expiry.listing_id = s.listing_id
    LEFT JOIN auction_funding funding ON funding.listing_id = s.listing_id
        AND funding.buyer = s.buyer AND s.currency = 'coins'
    LEFT JOIN LATERAL (
        -- Use the latest operation for each phase of this sale, in the current recovery generation.
        SELECT command.command, greatest(r.created_at, decision.created_at) AS updated_at
        FROM (
            SELECT DISTINCT ON (o.command) o.operation_id, o.command
            FROM bazaar_game_outbox o
            WHERE o.listing_id = s.listing_id AND o.intent::jsonb->>'sale_id' = s.id::text
              AND (o.command = CASE l.kind WHEN 'character' THEN 'BindBazaarCharacterTransfer'
                                          ELSE 'DeliverBazaarItem' END
                   OR (s.currency = 'gold' AND o.command = 'PayoutBazaarGold'))
            ORDER BY o.command, o.source_revision DESC
        ) command
        JOIN bazaar_authority_receipts r USING (operation_id)
        JOIN bazaar_game_issuer issuer ON issuer.singleton AND issuer.recovery_generation = r.recovery_generation
        JOIN LATERAL (
            SELECT d.created_at FROM bazaar_authority_decisions d
            WHERE d.operation_id = r.operation_id AND d.recovery_generation = r.recovery_generation
            ORDER BY d.created_at LIMIT 1
        ) decision ON true
        WHERE r.outcome = 'REJECTED'
          AND (command.command <> 'BindBazaarCharacterTransfer'
               OR r.receipt::jsonb->>'result_code' IS DISTINCT FROM 'CHAR_CMD_INTENT_EXPIRED')
          AND NOT EXISTS (SELECT 1 FROM bazaar_authority_conflicts c WHERE c.operation_id = r.operation_id)
        ORDER BY (command.command = 'PayoutBazaarGold') DESC
        LIMIT 1
    ) refusal ON l.state = 'awaiting_delivery' AND s.completed_at IS NULL
    UNION ALL
    -- The winner can have a funding disposition before a settlement exists.
    SELECT 2, l.id, l.id, l.kind::text, l.currency::text, l.price,
           funding.state, funding.updated_at, NULL
    FROM auction_funding funding JOIN bazaar_listings l ON l.id = funding.listing_id
    WHERE funding.buyer = $1 AND funding.state IS NOT NULL AND l.state <> 'completed'
      AND NOT EXISTS (SELECT 1 FROM bazaar_settlements s WHERE s.listing_id = l.id)
    UNION ALL
    SELECT 2, s.id, l.id, l.kind::text, l.currency::text, s.gross_amount, 'matched', s.updated_at, NULL
    FROM bazaar_item_sales s JOIN bazaar_listings l ON l.id = s.listing_id
    WHERE (s.buyer = $1 OR s.seller = $1) AND ($2 IS NULL OR s.listing_id = $2)
    AND NOT EXISTS (SELECT 1 FROM bazaar_settlements settled WHERE settled.listing_id = l.id)
    AND NOT EXISTS (SELECT 1 FROM bazaar_authority_gold_sales settled WHERE settled.listing_id = l.id)
)
SELECT ranked.section, ranked.listing, ranked.kind, ranked.currency, ranked.amount,
       ranked.state, ranked.updated_at, ranked.standing, ranked.id AS reference,
       payment.state AS payment,
       CASE WHEN ranked.section = 1 THEN
           CASE WHEN ranked.currency = 'coins' THEN coin.amount ELSE gold.amount END
       END AS reserve
FROM (
    SELECT *, row_number() OVER (PARTITION BY section ORDER BY updated_at DESC, id DESC) AS position
    FROM activity
) ranked
LEFT JOIN bazaar_listings auction ON ranked.section = 1 AND auction.id = ranked.listing
LEFT JOIN auction_funding payment ON payment.listing_id=auction.id AND payment.buyer=$1 AND auction.state<>'completed'
LEFT JOIN bazaar_coin_holds coin ON ranked.currency = 'coins' AND coin.id = auction.reservation
    AND coin.account_id = $1 AND NOT coin.completed
-- Last confirmed balance for this account only. A release or payout supersedes
-- the original hold. Never substitute a bid maximum for missing evidence.
LEFT JOIN LATERAL (
    SELECT CASE WHEN h.audited_generation = issuer.recovery_generation AND r.outcome = 'COMMITTED'
                 AND NOT EXISTS (SELECT FROM bazaar_authority_conflicts c WHERE c.operation_id=o.operation_id)
                THEN (r.receipt::jsonb->'result_data'->>
                    CASE o.command WHEN 'HoldBazaarGold' THEN 'held_amount' ELSE 'remaining_held' END)::bigint
           END AS amount
    FROM bazaar_game_outbox o
    JOIN bazaar_command_receipt_heads h USING (operation_id)
    JOIN bazaar_game_issuer issuer ON issuer.singleton
    LEFT JOIN bazaar_authority_receipts r ON r.operation_id=o.operation_id
        AND r.recovery_generation=issuer.recovery_generation
    WHERE ranked.currency='gold' AND o.listing_id=auction.id AND o.intent::jsonb->>'buyer_account_id'=$1::uuid::text
        AND o.command IN ('HoldBazaarGold','ReleaseBazaarGold','PayoutBazaarGold')
    ORDER BY o.source_revision DESC LIMIT 1
) gold ON ranked.currency='gold'
WHERE position > $3 AND position <= $3 + $4::bigint
ORDER BY section, position
