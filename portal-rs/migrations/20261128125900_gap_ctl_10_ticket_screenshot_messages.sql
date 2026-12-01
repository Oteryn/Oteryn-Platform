-- Keep preexisting ticket-only screenshots readable during and after rollout.
ALTER TABLE ticket_messages ADD CONSTRAINT ticket_messages_id_ticket_key UNIQUE (id, ticket_id);
ALTER TABLE ticket_screenshots ADD COLUMN message_id uuid;
ALTER TABLE ticket_screenshots ADD CONSTRAINT ticket_screenshots_message_fkey
    FOREIGN KEY (message_id, ticket_id) REFERENCES ticket_messages (id, ticket_id) ON DELETE CASCADE;

CREATE INDEX ticket_screenshots_message ON ticket_screenshots (message_id, ticket_id)
    WHERE message_id IS NOT NULL;
