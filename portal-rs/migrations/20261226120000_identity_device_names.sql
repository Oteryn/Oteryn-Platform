ALTER TABLE account_passkeys ADD COLUMN label text
    CHECK (char_length(label) BETWEEN 1 AND 48);
ALTER TABLE account_mfa_tokens ADD COLUMN label text
    CHECK (label IS NULL OR (purpose = 'trusted' AND char_length(label) BETWEEN 1 AND 48));
