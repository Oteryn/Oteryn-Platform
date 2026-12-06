ALTER TABLE web_rate_limits
    ADD COLUMN limit_threshold bigint CHECK (limit_threshold > 0),
    ADD COLUMN denied boolean NOT NULL DEFAULT false;
