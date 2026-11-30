-- Retain the first maturity refusal on its original, publisher-bound intent.
-- A refusal does not consume authorization or create a Wallet receipt.
ALTER TABLE wallet_coin_wire_intents
    ADD COLUMN maturity_transferable bigint,
    ADD COLUMN maturity_eligible_at timestamptz,
    ADD CHECK (maturity_transferable >= 0
               AND (maturity_transferable IS NULL) = (maturity_eligible_at IS NULL));
