CREATE OR REPLACE VIEW support_report_queue AS
    SELECT id, reporter_account_id, report_type, category, target_reference,
           evidence_summary, status, public_outcome, moderator_notes, lock_version,
           created_at, processed_at
    FROM player_reports
    UNION ALL
    SELECT id, account_id, 'atlas', 'map-error',
           format('Atlas · (%s, %s, %s) · %s', x, y, floor,
                  coalesce(world_version_id::text, 'Unknown publication / Nieznana publikacja')), description,
           coalesce(moderation_phase, CASE status
               WHEN 'pending' THEN 'submitted'
               WHEN 'resolved' THEN 'actioned'
               ELSE status
           END),
           public_outcome, moderator_notes, lock_version, created_at, processed_at
    FROM atlas_map_reports;
