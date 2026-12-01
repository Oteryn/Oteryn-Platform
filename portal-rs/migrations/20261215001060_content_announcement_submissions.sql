CREATE TABLE announcement_submissions (
    actor_id uuid NOT NULL,
    submission_id uuid NOT NULL,
    announcement_id uuid NOT NULL UNIQUE REFERENCES announcements(id),
    input_digest bytea NOT NULL CHECK (octet_length(input_digest) = 32),
    PRIMARY KEY (actor_id, submission_id)
);
