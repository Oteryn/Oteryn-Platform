-- Reconcile disposals completed while the receipt triggers were being installed.
DELETE FROM staff_create_receipts r USING account_terminations t
WHERE r.operation = 'staff_invitation' AND r.actor = t.account_id AND t.disposed_at IS NOT NULL;

UPDATE staff_create_receipts r
SET result_id = '00000000-0000-0000-0000-000000000000', input_sha256 = decode(repeat('00', 32), 'hex')
WHERE r.operation = 'staff_invitation' AND r.result_id <> '00000000-0000-0000-0000-000000000000'
  AND NOT EXISTS (SELECT FROM staff_invitations i WHERE i.id = r.result_id);
