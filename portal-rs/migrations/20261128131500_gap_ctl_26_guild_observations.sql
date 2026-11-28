-- A guild's date range also contains observations of members who have left.
CREATE INDEX stats_character_daily_guild_history
    ON stats_character_daily (guild, world, day, character_ref)
    WHERE guild IS NOT NULL;
