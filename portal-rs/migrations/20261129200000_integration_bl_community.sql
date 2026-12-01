-- Stable name evidence for joining a name-only online roster to a profile.
-- Existing snapshots conservatively use their observation time as the floor.
ALTER TABLE public_snapshots ADD COLUMN profile_name_observed_at bigint;

-- Delivered or queued submissions are already recorded in referral_email_attempts.
-- Count valid refusals too, without storing the submitted address.
CREATE TABLE referral_email_refusals (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    inviter_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    kind text NOT NULL CHECK (kind IN ('new', 'returning')),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
CREATE INDEX referral_email_refusals_budget ON referral_email_refusals(inviter_id, created_at);
CREATE INDEX referral_email_refusals_retention ON referral_email_refusals(created_at);
