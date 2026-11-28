-- Preserve the existing inbox vocabulary and add a portal-only category.
ALTER TABLE notifications
    DROP CONSTRAINT notifications_category_check,
    ADD CONSTRAINT notifications_category_check
        CHECK (category IN ('security', 'news', 'support', 'bazaar'));

-- Fan out subscriptions in bounded pages, outside the auction write transaction.
CREATE TABLE bazaar_notice_subscriptions (
    listing_id uuid NOT NULL REFERENCES bazaar_listings(id) ON DELETE CASCADE,
    kind text NOT NULL CHECK (kind IN ('ending-soon', 'matching-search')),
    transition_id uuid NOT NULL,
    occurred_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    run_after timestamptz NOT NULL,
    after_account uuid NOT NULL DEFAULT '00000000-0000-0000-0000-000000000000',
    done boolean NOT NULL DEFAULT false,
    PRIMARY KEY (listing_id, kind)
);
CREATE INDEX bazaar_notice_subscriptions_ready
    ON bazaar_notice_subscriptions(run_after, listing_id, kind) WHERE NOT done;
CREATE INDEX bazaar_notice_watches_by_listing ON bazaar_watches(listing_id, account);
CREATE INDEX bazaar_notice_pending_by_id ON bazaar_notification_outbox(id) WHERE state='pending';

CREATE FUNCTION bazaar_notice_deadline_id(listing uuid, deadline timestamptz) RETURNS uuid
LANGUAGE sql IMMUTABLE STRICT AS $$
    SELECT md5('bazaar-ending:' || listing::text || ':' || extract(epoch FROM deadline)::text)::uuid
$$;

-- Retain upcoming reminders for watches that predate this migration.
INSERT INTO bazaar_notice_subscriptions(listing_id, kind, transition_id, run_after)
SELECT l.id, 'ending-soon', bazaar_notice_deadline_id(l.id, l.ends_at), l.ends_at - interval '1 hour'
FROM bazaar_listings l
WHERE l.form = 'auction' AND l.state = 'active' AND l.ends_at > statement_timestamp()
    AND EXISTS (SELECT 1 FROM bazaar_watches WHERE listing_id = l.id);

CREATE FUNCTION bazaar_capture_auction_notice() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    event_id uuid;
BEGIN
    IF OLD.state = 'active' AND NEW.state = 'active'
        AND OLD.leader IS NOT NULL AND NEW.leader IS NOT NULL
        AND OLD.leader <> NEW.leader THEN
        -- A replacement leader is written only in the accepted bid transaction.
        event_id := uuidv7();
        INSERT INTO bazaar_notification_outbox(transition_id, listing_id, recipient_id, evidence_id, kind)
        VALUES (event_id, NEW.id, OLD.leader, event_id, 'outbid');
    END IF;

    IF OLD.state = 'awaiting_delivery' AND NEW.state = 'completed' THEN
        -- Both settlement writers persist completion before updating the listing.
        INSERT INTO bazaar_notification_outbox(transition_id, listing_id, recipient_id, evidence_id, kind)
        SELECT sale.id, NEW.id, sale.buyer, sale.id, 'won'
        FROM (
            SELECT id, buyer, seller FROM bazaar_settlements
                WHERE listing_id = NEW.id AND completed_at IS NOT NULL AND NEW.currency = 'coins'
            UNION ALL
            SELECT id, buyer, seller FROM bazaar_authority_gold_sales
                WHERE listing_id = NEW.id AND completed_at IS NOT NULL AND NEW.currency = 'gold'
        ) sale
        WHERE sale.buyer = NEW.leader AND sale.seller = NEW.owner
        ON CONFLICT (transition_id, recipient_id, kind) DO NOTHING;
    END IF;

    IF NEW.state = 'active' AND (OLD.state <> 'active' OR OLD.ends_at <> NEW.ends_at) THEN
        INSERT INTO bazaar_notice_subscriptions(listing_id, kind, transition_id, run_after)
        VALUES (NEW.id, 'ending-soon', bazaar_notice_deadline_id(NEW.id, NEW.ends_at),
                NEW.ends_at - interval '1 hour')
        ON CONFLICT (listing_id, kind) DO UPDATE
            SET transition_id = EXCLUDED.transition_id, run_after = EXCLUDED.run_after,
                occurred_at = EXCLUDED.occurred_at, after_account = DEFAULT, done = false;
    END IF;

    IF OLD.state <> 'active' AND NEW.state = 'active' THEN
        INSERT INTO bazaar_notice_subscriptions(listing_id, kind, transition_id, run_after)
        VALUES (NEW.id, 'matching-search', uuidv7(), clock_timestamp())
        ON CONFLICT (listing_id, kind) DO UPDATE
            SET transition_id = EXCLUDED.transition_id, run_after = EXCLUDED.run_after,
                occurred_at = EXCLUDED.occurred_at, after_account = DEFAULT, done = false;
    ELSIF OLD.state = 'active' AND NEW.state <> 'active' THEN
        DELETE FROM bazaar_notice_subscriptions WHERE listing_id = NEW.id;
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER bazaar_capture_auction_notice
AFTER UPDATE OF leader, state, ends_at ON bazaar_listings
FOR EACH ROW WHEN (NEW.form = 'auction') EXECUTE FUNCTION bazaar_capture_auction_notice();

-- A watch added inside the final hour may come after the fan-out cursor passed it.
CREATE FUNCTION bazaar_capture_late_watch_notice() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    observed_at timestamptz;
BEGIN
    -- Serialize with the fan-out scan at the final-hour boundary.
    PERFORM pg_advisory_xact_lock(hashtextextended(NEW.listing_id::text, 64007));
    observed_at := clock_timestamp();
    INSERT INTO bazaar_notification_outbox(transition_id, listing_id, recipient_id, evidence_id, kind, created_at)
    SELECT deadline.id, l.id, NEW.account, deadline.id, 'ending-soon', clock_timestamp()
    FROM bazaar_listings l
    CROSS JOIN LATERAL (SELECT bazaar_notice_deadline_id(l.id, l.ends_at) AS id) deadline
    WHERE l.id = NEW.listing_id AND l.form = 'auction' AND l.state = 'active'
        AND l.ends_at > observed_at AND l.ends_at <= observed_at + interval '1 hour'
    ON CONFLICT (transition_id, recipient_id, kind) DO NOTHING;
    RETURN NEW;
END;
$$;

CREATE TRIGGER bazaar_capture_late_watch_notice
AFTER INSERT ON bazaar_watches
FOR EACH ROW EXECUTE FUNCTION bazaar_capture_late_watch_notice();
