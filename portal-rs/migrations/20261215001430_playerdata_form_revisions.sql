-- Revisions survive note deletion and contain no note text or source identifiers.
CREATE TABLE pd_journal_form_revisions (
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    surface text NOT NULL CHECK (surface IN ('weekly-note', 'session-note', 'character-note', 'report-email', 'atlas')),
    revision uuid NOT NULL,
    PRIMARY KEY (account_id, surface)
);

CREATE TABLE pd_journal_deleted_goal_requests (
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    id uuid NOT NULL,
    PRIMARY KEY (account_id, id)
);

CREATE INDEX pd_g9_character_note_lineage
    ON pd_g9_records (account_id, character_id)
    WHERE record_kind='HUNT_SEGMENT';

-- A character annotation can survive the expiry of one session if another
-- complete source session remains. A session with an expired member cannot.
CREATE FUNCTION pd_has_unexpired_note_source(subject uuid, kind text, target uuid, cutoff bigint)
RETURNS boolean LANGUAGE sql STABLE AS $$
    SELECT EXISTS (
        SELECT 1 FROM pd_g9_records final
        WHERE final.account_id=subject AND final.record_kind='HUNT_SEGMENT'
          AND ((kind='session' AND final.session_id=target)
               OR (kind='character' AND final.character_id=target))
          AND (final.record->>'final_segment')::boolean
          AND final.expires_at>cutoff AND final.purged_at IS NULL
          AND NOT EXISTS (
              SELECT 1 FROM pd_g9_records member
              WHERE member.source_authority=final.source_authority
                AND member.account_id=final.account_id
                AND member.stream_generation=final.stream_generation
                AND member.session_id=final.session_id
                AND (member.expires_at<=cutoff OR member.purged_at IS NOT NULL)
          )
    )
$$;
