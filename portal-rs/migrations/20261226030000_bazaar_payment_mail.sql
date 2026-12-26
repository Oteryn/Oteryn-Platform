ALTER TABLE email_outbox ADD COLUMN bazaar_payment_listing uuid REFERENCES bazaar_listings(id);

UPDATE email_outbox m SET bazaar_payment_listing=p.listing_id
FROM bazaar_auction_payment_windows p
CROSS JOIN (VALUES ('auction-payment-due'),('auction-payment-reminder')) AS k(kind)
WHERE m.delivered_at IS NULL AND m.account_id=p.buyer AND m.id=left(encode(sha256(convert_to(
    concat_ws(':','oteryn-notify-money-v1',k.kind,p.listing_id,p.buyer),'UTF8')), 'hex'),32)::uuid;

CREATE VIEW bazaar_open_payment_windows AS
SELECT p.listing_id, p.buyer, p.price, p.original_reserve, p.deadline, l.ends_at
FROM bazaar_auction_payment_windows p
JOIN bazaar_listings l ON l.id=p.listing_id
WHERE l.state='active' AND p.price>p.original_reserve
  AND NOT EXISTS (SELECT FROM bazaar_auction_funding_failures f WHERE f.listing_id=l.id)
  AND NOT EXISTS (SELECT FROM bazaar_funding_reversals v WHERE v.listing_id=l.id)
  AND NOT EXISTS (SELECT FROM bazaar_auction_annulments a WHERE a.listing_id=l.id);
