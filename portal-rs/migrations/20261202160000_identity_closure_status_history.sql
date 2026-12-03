-- Status retains the last trusted projection for a completed termination
-- after the live account snapshot moves on to a different termination.
CREATE TABLE plat3_closure_terminal_projections (
    termination_id uuid PRIMARY KEY REFERENCES plat3_closure_work(termination_id),
    epoch text NOT NULL,
    record jsonb NOT NULL
);
