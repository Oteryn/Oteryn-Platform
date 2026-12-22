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

-- A CHECK cannot sum rows. Only the publishing transaction adds rewards and no
-- one changes them (see below), so the sum needs no lock.
CREATE FUNCTION pass_season_premium_cap() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF (SELECT COALESCE(sum(premium_days), 0) FROM pass_rewards
        WHERE season_id = NEW.season_id) > 56 THEN
        RAISE EXCEPTION 'A season can give at most 56 Premium days'
            USING ERRCODE = '23514', CONSTRAINT = 'pass_season_premium_cap';
    END IF;
    RETURN NULL;
END;
$$;
CREATE TRIGGER pass_season_premium_cap
    AFTER INSERT ON pass_rewards
    FOR EACH ROW WHEN (NEW.kind = 'PREMIUM_TIME')
    EXECUTE FUNCTION pass_season_premium_cap();

-- Players buy a season by what it lists, so a published season never changes.
CREATE FUNCTION pass_season_immutable() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'published pass seasons are immutable';
END;
$$;
CREATE TRIGGER pass_seasons_immutable BEFORE UPDATE OR DELETE ON pass_seasons
    FOR EACH ROW EXECUTE FUNCTION pass_season_immutable();
CREATE TRIGGER pass_challenges_immutable BEFORE UPDATE OR DELETE ON pass_challenges
    FOR EACH ROW EXECUTE FUNCTION pass_season_immutable();
CREATE TRIGGER pass_rewards_immutable BEFORE UPDATE OR DELETE ON pass_rewards
    FOR EACH ROW EXECUTE FUNCTION pass_season_immutable();

-- The season row carries the transaction that inserted it, so only that
-- transaction can add challenges and rewards. Publication uses no savepoint,
-- which would give the season row a different transaction number.
CREATE FUNCTION pass_season_published() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pass_seasons
        WHERE id = NEW.season_id AND xmin = pg_current_xact_id()::xid) THEN
        RAISE EXCEPTION 'challenges and rewards are added only when a season is published';
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER pass_challenges_published BEFORE INSERT ON pass_challenges
    FOR EACH ROW EXECUTE FUNCTION pass_season_published();
CREATE TRIGGER pass_rewards_published BEFORE INSERT ON pass_rewards
    FOR EACH ROW EXECUTE FUNCTION pass_season_published();
