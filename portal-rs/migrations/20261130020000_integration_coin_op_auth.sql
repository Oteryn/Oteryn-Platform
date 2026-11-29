CREATE TABLE wallet_op_authorizations (
    operation_id uuid PRIMARY KEY,
    effect text NOT NULL CHECK (effect IN ('browser_transfer', 'bazaar_bid', 'bazaar_payment', 'store_grant')),
    sender_id uuid NOT NULL REFERENCES accounts(id),
    recipient_id uuid NOT NULL,
    amount bigint NOT NULL CHECK (amount > 0),
    context text NOT NULL,
    session_hash bytea NOT NULL CHECK (octet_length(session_hash) = 32),
    security_generation bigint NOT NULL,
    factor text NOT NULL CHECK (factor IN ('none', 'email', 'totp')),
    email_digest bytea CHECK (octet_length(email_digest) = 32),
    expires_at timestamptz NOT NULL,
    verified_at timestamptz,
    consumed_at timestamptz,
    CHECK (email_digest IS NULL OR (factor = 'email' AND verified_at IS NULL)),
    CHECK (consumed_at IS NULL OR verified_at IS NOT NULL)
);

CREATE INDEX wallet_op_authorizations_sender
    ON wallet_op_authorizations (sender_id, recipient_id)
    WHERE effect = 'browser_transfer' AND consumed_at IS NOT NULL;
CREATE INDEX wallet_op_authorizations_account ON wallet_op_authorizations (sender_id);

-- Called under the identity and Wallet locks. The update is part of the
-- effect transaction, so rollback leaves the proof unspent.
CREATE FUNCTION wallet_consume_op_authorization(
    key uuid, kind text, sender uuid, recipient uuid, quantity bigint,
    details text, session_id bytea, needs_step_up boolean
) RETURNS boolean LANGUAGE sql AS $$
    WITH used AS (
        UPDATE wallet_op_authorizations p SET consumed_at = clock_timestamp()
        FROM accounts a
        WHERE p.operation_id = key AND p.effect = kind AND p.sender_id = sender
          AND p.recipient_id = recipient AND p.amount = quantity AND p.context = details
          AND p.session_hash = session_id AND p.consumed_at IS NULL
          AND p.verified_at IS NOT NULL AND p.expires_at > clock_timestamp()
          AND a.id = sender AND a.status = 'active' AND a.email_verified_at IS NOT NULL
          AND a.native_security_generation = p.security_generation
          AND (NOT needs_step_up OR p.factor = CASE WHEN EXISTS (
              SELECT FROM account_mfa_totp t WHERE t.account_id = sender AND t.confirmed
          ) THEN 'totp' ELSE 'email' END)
          AND EXISTS (
              SELECT FROM web_sessions s WHERE s.id_hash = p.session_hash AND s.account_id = sender
                AND s.idle_expires_at > clock_timestamp() AND s.absolute_expires_at > clock_timestamp()
              FOR SHARE
          )
        RETURNING p.operation_id
    )
    SELECT EXISTS (SELECT FROM used)
$$;

CREATE FUNCTION wallet_notice_browser_transfer(
    operation uuid, sender uuid, recipient uuid, quantity bigint, occurred_at timestamptz
) RETURNS void LANGUAGE sql AS $$
    WITH message AS (
        SELECT id, email,
               CASE WHEN coalesce(mail_locale,locale)='pl' THEN 'Monety wysłane'
                    ELSE 'Coins sent' END AS subject,
               CASE WHEN coalesce(mail_locale,locale)='pl'
                    THEN format('Wysłano %s monet do %s. Operacja %s, %s UTC.', quantity, recipient,
                                operation, to_char(occurred_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS'))
                    ELSE format('Sent %s coins to %s. Operation %s, %s UTC.', quantity, recipient,
                                operation, to_char(occurred_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS'))
                END AS body
        FROM accounts WHERE id=sender AND email_verified_at IS NOT NULL
    ), mail AS (
        INSERT INTO email_outbox (account_id,category,recipient,subject,text_body,html_body)
        SELECT id,'security',email,subject,body,'<p>'||body||'</p>' FROM message RETURNING id
    )
    INSERT INTO outbox (kind,payload,idempotency_key)
    SELECT 'notify.email',to_jsonb(id),'wallet-transfer:'||operation::text FROM mail
$$;

-- The browser backend only calls the legacy ledger entry point after matching
-- the authenticated session. Consume at the insert where the ledger owns the
-- transaction. Existing callers and historical transfers have no proof row.
CREATE FUNCTION wallet_consume_browser_transfer() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    proof wallet_op_authorizations%ROWTYPE;
BEGIN
    SELECT * INTO proof FROM wallet_op_authorizations WHERE operation_id = NEW.id;
    IF FOUND THEN
        IF NOT wallet_consume_op_authorization(
            NEW.id, 'browser_transfer', NEW.sender_id, NEW.recipient_id, NEW.amount,
            '', proof.session_hash, proof.factor <> 'none'
        ) THEN
            RAISE EXCEPTION 'outgoing authorization refused' USING ERRCODE = 'PWA01';
        END IF;
        PERFORM wallet_notice_browser_transfer(
            NEW.id, NEW.sender_id, NEW.recipient_id, NEW.amount, clock_timestamp()
        );
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER wallet_transfer_consume_authorization BEFORE INSERT ON wallet_transfers
    FOR EACH ROW EXECUTE FUNCTION wallet_consume_browser_transfer();

-- The purchase repository writes the canonical request and order after the
-- Wallet debit. A mismatched quote must roll back both consumption and debit.
CREATE FUNCTION wallet_verify_store_grant_authorization() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NOT EXISTS (
        SELECT FROM store_orders o JOIN store_purchase_requests r USING (purchase_request_id)
        WHERE o.wallet_operation_id = NEW.operation_id AND r.purchase_request_id = NEW.operation_id
          AND o.account_id = NEW.sender_id AND r.account_id = NEW.sender_id
          AND o.total_price = NEW.amount AND r.result = 'ACCEPTED'
          AND r.request_digest = NEW.context
    ) THEN
        RAISE EXCEPTION 'store grant authorization refused' USING ERRCODE = 'PWA01';
    END IF;
    RETURN NULL;
END
$$;

CREATE CONSTRAINT TRIGGER wallet_store_grant_authorization
    AFTER UPDATE OF consumed_at ON wallet_op_authorizations
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    WHEN (NEW.effect = 'store_grant' AND NEW.consumed_at IS NOT NULL AND OLD.consumed_at IS NULL)
    EXECUTE FUNCTION wallet_verify_store_grant_authorization();

ALTER TABLE bazaar_authority_bid_requests
    ADD COLUMN funding_authorization uuid REFERENCES wallet_op_authorizations(operation_id),
    ADD CHECK (funding_authorization IS NULL OR funding_authorization = request_id);
CREATE INDEX bazaar_bid_funding_authorization ON bazaar_authority_bid_requests (funding_authorization)
    WHERE funding_authorization IS NOT NULL;
CREATE INDEX bazaar_bids_funding_lookup ON bazaar_bids (listing_id, account, id DESC);
