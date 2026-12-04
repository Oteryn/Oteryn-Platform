CREATE TABLE store_catalog_browser_activation_requests (
    request_id uuid PRIMARY KEY,
    previous_revision text REFERENCES store_price_list_imports,
    catalog_revision text NOT NULL REFERENCES store_price_list_imports,
    generation bigint NOT NULL CHECK (generation >= 0),
    requested_by uuid NOT NULL,
    UNIQUE (generation, catalog_revision),
    CHECK (previous_revision IS DISTINCT FROM catalog_revision)
);

-- Approval records the request ID in the existing immutable activation history.
CREATE TRIGGER store_catalog_browser_activation_requests_immutable
    BEFORE UPDATE OR DELETE ON store_catalog_browser_activation_requests
    FOR EACH ROW EXECUTE FUNCTION store_catalog_reject_mutation();
