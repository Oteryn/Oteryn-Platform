-- Keep a superseded acknowledgement after the raw inbox body expires.
ALTER TABLE league_feed_requests
    ADD COLUMN superseded boolean NOT NULL DEFAULT false;
