-- Existing receipts remain the original entitlement for historical purchases.
-- Bind each new grant to the buyer on its originating purchase.
ALTER TABLE collection_pvp_purchases
    ADD CONSTRAINT collection_pvp_purchases_id_account_key UNIQUE (id, account_id);

CREATE TABLE collection_pvp_set_grants (
    purchase_id uuid NOT NULL,
    account_id uuid NOT NULL,
    card_id uuid NOT NULL REFERENCES collection_cards(id),
    quantity integer NOT NULL CHECK (quantity BETWEEN 1 AND 100),
    PRIMARY KEY (purchase_id, card_id),
    FOREIGN KEY (purchase_id, account_id) REFERENCES collection_pvp_purchases(id, account_id)
);

CREATE INDEX collection_pvp_set_grants_card_idx ON collection_pvp_set_grants(card_id);
