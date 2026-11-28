-- Legacy attempts keep their bindings and expiry. Without a recorded
-- generation they cannot authorize another signature.
ALTER TABLE native_admissions
    ADD COLUMN security_generation bigint CHECK (security_generation > 0);
