-- Private staff notes are excluded from Game publication and player projections.
ALTER TABLE support_enforcement_decisions ADD COLUMN moderator_notes text;
