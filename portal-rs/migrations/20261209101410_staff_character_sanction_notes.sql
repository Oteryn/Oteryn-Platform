ALTER TABLE support_enforcement_decisions
    ADD COLUMN moderator_notes text CHECK (char_length(moderator_notes) <= 8000);
