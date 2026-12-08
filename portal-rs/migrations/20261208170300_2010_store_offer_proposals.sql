-- Browser proposals are separate from Game-imported and activatable revisions.
CREATE TABLE store_offer_proposals (
    base_revision text NOT NULL,
    source_offer_key text NOT NULL,
    offer_key text NOT NULL CHECK (offer_key ~ '^[a-z0-9][a-z0-9_.:-]{0,127}$'),
    unit_price bigint NOT NULL CHECK (unit_price > 0),
    proposal_revision text NOT NULL CHECK (proposal_revision ~ '^[0-9a-f]{64}$'),
    proposed_at timestamptz NOT NULL DEFAULT now(),
    FOREIGN KEY (base_revision, source_offer_key) REFERENCES store_offers(catalog_revision, offer_key),
    PRIMARY KEY (base_revision, source_offer_key, offer_key, unit_price),
    CHECK (offer_key <> source_offer_key)
);
CREATE INDEX store_offer_proposals_by_base ON store_offer_proposals(base_revision, proposed_at DESC, proposal_revision);
