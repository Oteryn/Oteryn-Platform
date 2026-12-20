-- Record only the cohort facts from the admitted, locked auction snapshot.
-- Earlier settlements have no sale-fact record and are deliberately excluded.
CREATE TABLE bazaar_character_sale_facts (
    listing_id uuid PRIMARY KEY REFERENCES bazaar_listings(id),
    world_id uuid NOT NULL,
    vocation smallint NOT NULL CHECK (vocation BETWEEN 1 AND 6),
    level numeric(20,0) NOT NULL CHECK (level BETWEEN 1 AND 18446744073709551615),
    recorded_at timestamptz NOT NULL DEFAULT clock_timestamp()
);

CREATE INDEX bazaar_character_sale_cohort
    ON bazaar_character_sale_facts (world_id, vocation, recorded_at);

CREATE FUNCTION bazaar_record_character_sale_facts() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO bazaar_character_sale_facts (listing_id, world_id, vocation, level)
    SELECT l.id, a.world_id, (s.snapshot->>'vocation')::smallint,
           (s.snapshot->>'level')::numeric
    FROM bazaar_listings l
    JOIN bazaar_authority_assets a ON a.listing_id = l.id
    CROSS JOIN LATERAL (
        SELECT CASE WHEN r.receipt IS JSON OBJECT THEN
                   r.receipt::jsonb #> '{result_data,signed_snapshot,snapshot}'
               END AS snapshot
        FROM bazaar_game_outbox o
        JOIN bazaar_authority_receipts r ON r.operation_id = o.operation_id
        WHERE o.listing_id = l.id AND o.command = 'LockBazaarCharacter'
          AND r.outcome = 'COMMITTED'
        ORDER BY o.source_revision DESC, r.recovery_generation DESC
        LIMIT 1
    ) s
    WHERE l.id = NEW.listing_id AND l.kind = 'character' AND l.form = 'auction'
      AND a.publication_consent AND a.refusal_code IS NULL
      AND s.snapshot->>'listing_id' = l.id::text
      AND s.snapshot->>'world_id' = a.world_id::text
      AND s.snapshot->>'character_id' = a.asset_id::text
      AND s.snapshot->>'vocation' IN ('1', '2', '3', '4', '5', '6')
      AND CASE WHEN s.snapshot->>'level' ~ '^[1-9][0-9]{0,19}$'
               THEN (s.snapshot->>'level')::numeric <= 18446744073709551615 ELSE false END
    ON CONFLICT (listing_id) DO NOTHING;
    RETURN NEW;
END;
$$;

CREATE TRIGGER bazaar_coin_character_sale_facts AFTER UPDATE OF completed_at ON bazaar_settlements
FOR EACH ROW WHEN (OLD.completed_at IS NULL AND NEW.completed_at IS NOT NULL)
EXECUTE FUNCTION bazaar_record_character_sale_facts();

CREATE TRIGGER bazaar_gold_character_sale_facts AFTER UPDATE OF completed_at ON bazaar_authority_gold_sales
FOR EACH ROW WHEN (OLD.completed_at IS NULL AND NEW.completed_at IS NOT NULL)
EXECUTE FUNCTION bazaar_record_character_sale_facts();

-- Persist both published and suppressed results across portal replicas and restarts.
CREATE TABLE bazaar_character_valuation_cache (
    day date NOT NULL,
    world_id uuid NOT NULL,
    vocation smallint NOT NULL,
    band integer NOT NULL,
    currency bazaar_currency NOT NULL,
    prices text[],
    PRIMARY KEY (day, world_id, vocation, band, currency),
    CHECK (prices IS NULL OR cardinality(prices) = 3)
);
