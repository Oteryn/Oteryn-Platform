ALTER TABLE accounts ADD COLUMN display_name_revision bigint NOT NULL DEFAULT 0;

-- Both owner and staff update this row under the account lock. A rollback
-- restores both the name and its revision, including when audit insertion fails.
CREATE FUNCTION advance_account_display_name_revision() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    NEW.display_name_revision := OLD.display_name_revision + 1;
    RETURN NEW;
END;
$$;
CREATE TRIGGER account_display_name_revision
    BEFORE UPDATE OF display_name ON accounts FOR EACH ROW
    WHEN (OLD.display_name IS DISTINCT FROM NEW.display_name)
    EXECUTE FUNCTION advance_account_display_name_revision();

CREATE FUNCTION audit_account_display_name_revision() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    SELECT NEW.after || jsonb_build_object('display_name_revision', display_name_revision)
      INTO STRICT NEW.after
      FROM accounts WHERE id = NEW.target::uuid;
    RETURN NEW;
END;
$$;
CREATE TRIGGER audit_account_display_name_revision
    BEFORE INSERT ON audit_log FOR EACH ROW
    WHEN ((NEW.action = 'account.profile.updated' AND NEW.target = NEW.actor::text)
          OR (NEW.action = 'players.account.edited' AND NEW.after->>'field' = 'display-name'))
    EXECUTE FUNCTION audit_account_display_name_revision();
