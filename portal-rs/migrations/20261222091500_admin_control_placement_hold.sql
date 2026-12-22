-- Finds the placement of one character whose outcome Game has not proven.
CREATE INDEX admin_control_placement_hold_idx
    ON admin_control_requests ((target->>'character_id'))
    WHERE operation = 'character.transfer.placement' AND NOT dry_run AND status <> 'succeeded';
