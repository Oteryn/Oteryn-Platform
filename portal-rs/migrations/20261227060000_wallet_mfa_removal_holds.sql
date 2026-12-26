-- Match credential writer lock order while installing capture and copying prior removals.
LOCK TABLE accounts IN EXCLUSIVE MODE;
LOCK TABLE audit_log IN SHARE ROW EXCLUSIVE MODE;

-- Identity audits removal before deleting the factor. Capture the generation
-- after the deletion, in the same transaction as the credential change.
CREATE CONSTRAINT TRIGGER wallet_credential_mfa_removal
AFTER INSERT ON audit_log
DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
WHEN (NEW.target = 'mfa' AND NEW.action = 'mfa.removed')
EXECUTE FUNCTION wallet_capture_credential_hold();

-- Historical generations are unknown. Keep the original event time and any
-- existing deadline or lift, including when restoring previously recorded keys.
INSERT INTO wallet_credential_holds (account_id, event_key, changed_at, hold_until)
SELECT a.actor, 'audit:' || a.id, a.created_at, wallet_credential_hold_until(a.created_at)
FROM audit_log a JOIN accounts subject ON subject.id = a.actor
WHERE a.target = 'mfa' AND a.action = 'mfa.removed'
ON CONFLICT (account_id, event_key) DO NOTHING;
