ALTER TABLE news_discussion_replies
    ADD COLUMN submission_id uuid,
    ADD COLUMN submission_digest bytea,
    ADD CONSTRAINT news_discussion_submission_fields CHECK (
        (submission_id IS NULL AND submission_digest IS NULL)
        OR (submission_id IS NOT NULL AND submission_digest IS NOT NULL
            AND octet_length(submission_digest) = 32)
    );

CREATE UNIQUE INDEX news_discussion_submission
    ON news_discussion_replies (author_id, submission_id)
    WHERE submission_id IS NOT NULL;
