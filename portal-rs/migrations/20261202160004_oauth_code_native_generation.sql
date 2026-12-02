-- Pending codes from before this migration have no approval generation.
-- Leave them NULL so redemption fails closed.
ALTER TABLE oauth_authorization_codes ADD COLUMN native_generation bigint;
