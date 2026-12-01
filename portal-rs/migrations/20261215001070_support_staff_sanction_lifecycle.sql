ALTER TABLE support_enforcement_decisions ADD COLUMN moderator_notes text;

CREATE OR REPLACE FUNCTION support_sanction_export_legacy() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE wire_kind smallint;
BEGIN
    -- Withdrawn permanent proposals never became effective or public.
    IF NEW.status = 'revoked' AND NEW.expires_at IS NULL AND NEW.approved_by IS NULL THEN
        RETURN NEW;
    END IF;
    wire_kind := CASE NEW.category WHEN 'warning' THEN 6 WHEN 'suspension' THEN 4 END;
    IF wire_kind IS NULL OR NEW.status = 'pending' THEN
        IF EXISTS (SELECT 1 FROM support_sanction_export_revisions WHERE sanction_stream_id=NEW.id) THEN
            RAISE EXCEPTION 'confirmed export cannot become private' USING ERRCODE = '23514';
        END IF;
        RETURN NEW;
    END IF;
    PERFORM support_sanction_export_append(NEW.id,NEW.account_id,NULL,wire_kind,
        CASE NEW.category WHEN 'warning' THEN 1 ELSE 3 END,
        support_sanction_export_text(NEW.public_reason),
        floor(extract(epoch FROM NEW.effective_at)*1000)::bigint,
        CASE WHEN wire_kind = 4 THEN floor(extract(epoch FROM NEW.expires_at)*1000)::bigint END,
        NEW.status = 'revoked' OR EXISTS (SELECT 1 FROM support_appeal_workflows
            WHERE sanction_id=NEW.id AND owner_id=NEW.account_id AND status='accepted'));
    RETURN NEW;
END $$;
