-- One hash for each attempt to send the mail, because a mail server can deliver
-- an attempt that it never confirmed. The receipt is readable only until the
-- existing mail disposal removes it.
ALTER TABLE email_outbox ADD COLUMN closure_receipt_hashes bytea[] NOT NULL DEFAULT '{}'
    CHECK (closure_receipt_hashes = '{}' OR category = 'security');
CREATE INDEX email_closure_receipt ON email_outbox USING gin(closure_receipt_hashes)
    WHERE closure_receipt_hashes <> '{}';

-- Keep private settings, short-lived holds and browser request records on
-- the same disposal boundary as their parent account data.
CREATE FUNCTION dispose_private_account_records(subject uuid) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    IF NOT EXISTS (
        SELECT FROM account_terminations t JOIN accounts a ON a.id=t.account_id
        WHERE t.account_id=subject AND t.disposed_at IS NOT NULL AND a.status='closed'
    ) THEN RETURN; END IF;

    DELETE FROM editorial_media_upload_receipts WHERE account_id = subject;
    DELETE FROM staff_create_receipts WHERE actor = subject;
    DELETE FROM puzzle_browser_publication_receipts WHERE actor = subject;
    DELETE FROM admin_integrity_mutation_receipts WHERE actor = subject;
    DELETE FROM staff_account_flags WHERE account_id = subject;
    DELETE FROM wallet_native_intent_limits WHERE account_id = subject;
    DELETE FROM wallet_credential_holds WHERE account_id = subject;
    DELETE FROM wallet_op_authorizations a
    WHERE a.sender_id=subject AND a.consumed_at IS NULL
      AND NOT EXISTS (SELECT FROM bazaar_authority_bid_requests b
                      WHERE b.funding_authorization=a.operation_id);
    DELETE FROM pass_progress p
    WHERE p.account_id=subject AND NOT p.paid AND p.purchase_key IS NULL
      AND NOT EXISTS (SELECT FROM pass_claims c
                      WHERE c.account_id=subject AND c.season_id=p.season_id);

    -- Retain the counterparty's consent, if any, without publishing the sale.
    PERFORM h.listing FROM bazaar_history_shares h JOIN bazaar_history_settled s ON s.id=h.listing
    WHERE subject IN (s.buyer,s.seller) ORDER BY h.listing FOR UPDATE OF h NOWAIT;
    DELETE FROM bazaar_history_shares h USING bazaar_history_settled s
    WHERE h.listing=s.id AND ((s.seller=subject AND h.buyer_at IS NULL)
                           OR (s.buyer=subject AND h.seller_at IS NULL));
    UPDATE bazaar_history_shares h
    SET seller_at=CASE WHEN s.seller<>subject THEN h.seller_at END,
        buyer_at=CASE WHEN s.buyer<>subject THEN h.buyer_at END
    FROM bazaar_history_settled s
    WHERE h.listing=s.id AND subject IN (s.buyer,s.seller);
END;
$$;

CREATE FUNCTION dispose_private_account_records_on_closure() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM dispose_private_account_records(NEW.account_id);
    RETURN NEW;
END;
$$;
CREATE TRIGGER private_account_records_disposal
    AFTER UPDATE OF disposed_at ON account_terminations
    FOR EACH ROW WHEN (OLD.disposed_at IS NULL AND NEW.disposed_at IS NOT NULL)
    EXECUTE FUNCTION dispose_private_account_records_on_closure();

SELECT dispose_private_account_records(account_id) FROM account_terminations
WHERE disposed_at IS NOT NULL;
