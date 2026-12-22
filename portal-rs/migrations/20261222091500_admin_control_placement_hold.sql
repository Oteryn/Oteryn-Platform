-- Finds the executed staff corrections of one character: the placement whose
-- outcome Game has not proven, and whatever else would make a new one stale.
CREATE INDEX admin_control_character_correction_idx
    ON admin_control_requests ((target->>'character_id'))
    WHERE NOT dry_run AND operation IN (
        'character.rename.staff', 'character.outfit.correct', 'character.item.compensate',
        'character.item.confiscate', 'character.transfer.placement'
    );
