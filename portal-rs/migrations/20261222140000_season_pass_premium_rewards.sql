-- A pass reward can give Premium days (owner decision 2026-12-22). Existing
-- rewards stay cosmetic. The caps match PASS_REWARD_MAX_DAYS and
-- PASS_SEASON_MAX_DAYS in the Store crate.
ALTER TABLE pass_rewards
    ADD COLUMN kind text NOT NULL DEFAULT 'COSMETIC',
    ADD COLUMN premium_days integer,
    ADD CONSTRAINT pass_rewards_kind_check CHECK (
        (kind = 'COSMETIC' AND premium_days IS NULL)
        OR (kind = 'PREMIUM_TIME' AND premium_days IS NOT NULL
            AND premium_days BETWEEN 1 AND 30
            AND grant_key = 'premium_time' AND grant_revision = '1')
    );

-- A CHECK cannot sum rows. The season lock orders concurrent writers, so the
-- second one counts the first one's days.
CREATE FUNCTION pass_season_premium_cap() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM 1 FROM pass_seasons WHERE id = NEW.season_id FOR NO KEY UPDATE;
    IF (SELECT COALESCE(sum(premium_days), 0) FROM pass_rewards
        WHERE season_id = NEW.season_id) > 56 THEN
        RAISE EXCEPTION 'A season can give at most 56 Premium days'
            USING ERRCODE = '23514', CONSTRAINT = 'pass_season_premium_cap';
    END IF;
    RETURN NULL;
END;
$$;
CREATE TRIGGER pass_season_premium_cap
    AFTER INSERT OR UPDATE OF season_id, kind, premium_days ON pass_rewards
    FOR EACH ROW WHEN (NEW.kind = 'PREMIUM_TIME')
    EXECUTE FUNCTION pass_season_premium_cap();
