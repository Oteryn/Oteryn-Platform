-- Preserve codes from concurrent sends while allowing sequential replacements.
ALTER TABLE account_mfa_tokens ADD COLUMN delivered_at timestamptz;
