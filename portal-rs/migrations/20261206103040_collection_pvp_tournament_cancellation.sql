ALTER TABLE collection_pvp_tournaments
    ADD CONSTRAINT collection_pvp_tournaments_status_with_cancellation
        CHECK (status IN ('registration','active','completed','cancelled')),
    DROP CONSTRAINT collection_pvp_tournaments_status_check;

ALTER TABLE collection_pvp_battles
    ADD CONSTRAINT collection_pvp_battles_status_with_cancellation
        CHECK (status IN ('pending','active','declined','completed','cancelled')),
    DROP CONSTRAINT collection_pvp_battles_status_check;
