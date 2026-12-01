CREATE INDEX support_appeal_workflows_staff_queue
    ON support_appeal_workflows (created_at DESC, sanction_id DESC)
    WHERE status IN ('requested', 'reviewing');
