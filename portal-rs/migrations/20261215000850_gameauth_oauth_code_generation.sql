-- A code without its original approval generation cannot be redeemed.
-- Leave existing rows unstamped so they age out without being reauthorized.
ALTER TABLE oauth_authorization_codes
    ADD COLUMN native_generation bigint CHECK (native_generation > 0);
