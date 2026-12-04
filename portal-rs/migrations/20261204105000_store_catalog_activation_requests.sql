CREATE TABLE store_catalog_activation_requests (
    id uuid PRIMARY KEY,
    catalog_revision text NOT NULL REFERENCES store_price_list_imports,
    previous_revision text REFERENCES store_price_list_imports,
    previous_sequence bigint NOT NULL CHECK (previous_sequence >= 0),
    requested_by uuid NOT NULL,
    approved_by uuid,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    CHECK (approved_by IS NULL OR approved_by <> requested_by),
    UNIQUE (catalog_revision, previous_sequence, requested_by)
);
