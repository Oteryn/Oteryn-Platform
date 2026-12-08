-- ENT-1. Give isolated Platform schemas their own ledger namespace as well.
DO $migration$
DECLARE
    relation_name text;
    platform_schema text := current_schema();
    ledger_schema text := CASE WHEN platform_schema = 'public' THEN 'entitlement'
        ELSE 'entitlement_' || md5(platform_schema) END;
BEGIN
    -- ADR 0046 gives the dedicated migration role database ownership. The
    -- built-in NOLOGIN owner avoids granting the migrator CREATEROLE.
    IF platform_schema = 'public' THEN
        EXECUTE format('CREATE SCHEMA %I AUTHORIZATION pg_database_owner', ledger_schema);
    ELSE
        EXECUTE format('CREATE SCHEMA %I', ledger_schema);
    END IF;
    EXECUTE replace(replace(replace($ddl$
CREATE DOMAIN entitlement.store_version AS numeric
    CHECK (VALUE BETWEEN 1 AND 18446744073709551615 AND VALUE = trunc(VALUE));
CREATE DOMAIN entitlement.digest AS bytea CHECK (octet_length(VALUE) = 32);
CREATE DOMAIN entitlement.commercial_time AS timestamptz
    CHECK (isfinite(VALUE) AND VALUE = date_trunc('second', VALUE));

CREATE TABLE entitlement.policy_artifacts (
    artifact_id uuid NOT NULL,
    artifact_revision entitlement.store_version NOT NULL,
    digest entitlement.digest NOT NULL CHECK (digest = sha256(canonical_bytes)),
    canonical_bytes bytea NOT NULL,
    PRIMARY KEY (artifact_id, artifact_revision, digest),
    UNIQUE (artifact_id, artifact_revision)
);
CREATE TABLE entitlement.product_versions (
    product_id text NOT NULL CHECK (octet_length(product_id) BETWEEN 1 AND 64
        AND product_id ~ '^[a-z][a-z0-9_]{0,31}(\.[a-z][a-z0-9_]{0,31}){1,3}$'),
    product_version entitlement.store_version NOT NULL,
    entitlement_type text NOT NULL CHECK (entitlement_type ~ '^[a-z][a-z0-9_]{0,31}$'),
    profile text NOT NULL CHECK (profile IN ('A','B','C','D','E')),
    scope text NOT NULL CHECK (scope IN ('account','character')),
    allow_open_end boolean NOT NULL,
    allow_hold boolean NOT NULL,
    release_rejected boolean NOT NULL,
    lease_policy text,
    post_delivery text NOT NULL CHECK (post_delivery IN (
        'reversible','compensating','deny_future_use','manual_reconciliation')),
    artifact_id uuid NOT NULL,
    artifact_revision entitlement.store_version NOT NULL,
    artifact_digest entitlement.digest NOT NULL,
    PRIMARY KEY (product_id, product_version),
    UNIQUE (product_id, product_version, profile, scope, allow_open_end),
    FOREIGN KEY (artifact_id, artifact_revision, artifact_digest)
        REFERENCES entitlement.policy_artifacts,
    CHECK (product_id <> 'oteryn.premium_time' OR product_version <> 1),
    CHECK (profile NOT IN ('A','B','E') OR scope = 'account'),
    CHECK (profile = 'D' OR NOT release_rejected),
    CHECK (
        (profile = 'B' AND product_version <= 9007199254740991 AND NOT allow_hold
         AND lease_policy IS NOT DISTINCT FROM 'oteryn.profile_b.lease.v1')
        OR (profile <> 'B' AND lease_policy IS NULL)
    )
);
CREATE TABLE entitlement.activation (
    product_id text NOT NULL,
    product_version entitlement.store_version NOT NULL,
    PRIMARY KEY (product_id, product_version),
    FOREIGN KEY (product_id, product_version) REFERENCES entitlement.product_versions
);
CREATE TABLE entitlement.store_units (
    catalog_revision text NOT NULL,
    offer_key text NOT NULL,
    unit_index integer NOT NULL CHECK (unit_index >= 0),
    unit_digest entitlement.digest NOT NULL,
    product_id text NOT NULL,
    product_version entitlement.store_version NOT NULL,
    PRIMARY KEY (catalog_revision, offer_key, unit_index),
    UNIQUE (catalog_revision, offer_key, unit_index, product_id, product_version),
    FOREIGN KEY (catalog_revision, offer_key) REFERENCES platform_schema.store_offers,
    FOREIGN KEY (product_id, product_version) REFERENCES entitlement.product_versions
);

CREATE TABLE entitlement.rights (
    entitlement_id uuid PRIMARY KEY DEFAULT uuidv7()
        CHECK (uuid_extract_version(entitlement_id) IS NOT DISTINCT FROM 7),
    product_id text NOT NULL,
    product_version entitlement.store_version NOT NULL,
    profile text NOT NULL,
    scope text NOT NULL,
    allow_open_end boolean NOT NULL,
    account_id uuid REFERENCES platform_schema.accounts(id),
    character_id uuid,
    issued_for_account_id uuid REFERENCES platform_schema.accounts(id),
    head bigint NOT NULL DEFAULT 1 CHECK (head >= 1),
    UNIQUE (entitlement_id, product_id, product_version),
    FOREIGN KEY (product_id, product_version, profile, scope, allow_open_end)
        REFERENCES entitlement.product_versions
            (product_id, product_version, profile, scope, allow_open_end),
    CHECK (
        (scope = 'account' AND account_id IS NOT NULL AND character_id IS NULL
         AND issued_for_account_id IS NULL)
        OR
        (scope = 'character' AND account_id IS NULL AND character_id IS NOT NULL
         AND issued_for_account_id IS NOT NULL)
    ),
    CHECK (profile <> 'B' OR head <= 9007199254740991)
);
CREATE UNIQUE INDEX entitlement_b_slot ON entitlement.rights
    (account_id, product_id, product_version) WHERE profile = 'B';
CREATE INDEX entitlement_by_account ON entitlement.rights (account_id, entitlement_id)
    WHERE account_id IS NOT NULL;
CREATE INDEX entitlement_by_historical_account ON entitlement.rights
    (issued_for_account_id, entitlement_id) WHERE issued_for_account_id IS NOT NULL;
CREATE INDEX entitlement_by_character ON entitlement.rights (character_id, entitlement_id)
    WHERE character_id IS NOT NULL;

CREATE TABLE entitlement.events (
    entitlement_id uuid NOT NULL REFERENCES entitlement.rights,
    revision bigint NOT NULL CHECK (revision >= 1),
    previous_revision bigint GENERATED ALWAYS AS (nullif(revision - 1, 0)) STORED,
    operation_id uuid NOT NULL UNIQUE,
    request_bytes bytea NOT NULL,
    request_digest entitlement.digest NOT NULL CHECK (request_digest = sha256(request_bytes)),
    event_kind text NOT NULL CHECK (event_kind IN (
        'grant_held','grant_active','activate','merge','reserve','cancel','revoke',
        'settle_completed','settle_rejected')),
    state text NOT NULL CHECK (state IN ('granted','active','reserved','cancelled','revoked','consumed')),
    effective_from entitlement.commercial_time NOT NULL,
    effective_until entitlement.commercial_time,
    reservation_id uuid,
    cause_kind text NOT NULL,
    cause_id uuid NOT NULL,
    decision_at timestamptz NOT NULL CHECK (isfinite(decision_at)),
    recorded_at timestamptz NOT NULL DEFAULT clock_timestamp() CHECK (isfinite(recorded_at)),
    revocation_decided_at timestamptz CHECK (isfinite(revocation_decided_at)),
    PRIMARY KEY (entitlement_id, revision),
    FOREIGN KEY (entitlement_id, previous_revision) REFERENCES entitlement.events,
    CHECK ((revision = 1) = (event_kind IN ('grant_held','grant_active'))),
    CHECK (effective_until IS NULL OR effective_from < effective_until),
    CHECK ((state = 'revoked') = (revocation_decided_at IS NOT NULL)),
    CHECK ((reservation_id IS NOT NULL) =
           (event_kind IN ('reserve','settle_completed','settle_rejected')))
);
ALTER TABLE entitlement.rights ADD CONSTRAINT entitlement_head_event
    FOREIGN KEY (entitlement_id, head) REFERENCES entitlement.events
    DEFERRABLE INITIALLY DEFERRED;

CREATE TABLE entitlement.source_events (
    source_kind text NOT NULL CHECK (source_kind IN (
        'order_unit','voucher_redemption','admin_grant','support_grant',
        'campaign_reward','referral_reward','season_pass_claim','migration_import')),
    source_record_id uuid NOT NULL,
    source_unit bigint NOT NULL CHECK (source_unit BETWEEN 0 AND 4294967295),
    entitlement_id uuid NOT NULL,
    revision bigint NOT NULL,
    product_id text NOT NULL,
    product_version entitlement.store_version NOT NULL,
    catalog_revision text,
    offer_key text,
    unit_index integer,
    PRIMARY KEY (source_kind, source_record_id, source_unit),
    UNIQUE (entitlement_id, revision),
    FOREIGN KEY (entitlement_id, revision) REFERENCES entitlement.events,
    FOREIGN KEY (entitlement_id, product_id, product_version)
        REFERENCES entitlement.rights (entitlement_id, product_id, product_version),
    FOREIGN KEY (catalog_revision, offer_key, unit_index, product_id, product_version)
        REFERENCES entitlement.store_units (catalog_revision, offer_key, unit_index, product_id, product_version),
    CHECK (num_nonnulls(catalog_revision, offer_key, unit_index) IN (0, 3)),
    CHECK ((source_kind = 'order_unit') = (catalog_revision IS NOT NULL))
);
CREATE TABLE entitlement.reservations (
    reservation_id uuid PRIMARY KEY,
    entitlement_id uuid NOT NULL,
    reserve_revision bigint NOT NULL,
    requesting_account_id uuid NOT NULL REFERENCES platform_schema.accounts(id),
    intended_character_id uuid NOT NULL,
    service_key text NOT NULL CHECK (service_key <> ''),
    service_version entitlement.store_version NOT NULL,
    delivery_operation_id uuid NOT NULL UNIQUE,
    character_operation_id uuid NOT NULL UNIQUE,
    UNIQUE (entitlement_id, reserve_revision),
    UNIQUE (entitlement_id, reservation_id),
    FOREIGN KEY (entitlement_id, reserve_revision) REFERENCES entitlement.events,
    CHECK (delivery_operation_id <> character_operation_id)
);
ALTER TABLE entitlement.events ADD CONSTRAINT entitlement_event_reservation
    FOREIGN KEY (entitlement_id, reservation_id)
    REFERENCES entitlement.reservations (entitlement_id, reservation_id)
    DEFERRABLE INITIALLY DEFERRED;
CREATE UNIQUE INDEX entitlement_one_reservation_outcome ON entitlement.events (reservation_id)
    WHERE event_kind IN ('settle_completed','settle_rejected');
CREATE INDEX entitlement_reservations_by_requester ON entitlement.reservations
    (requesting_account_id, reservation_id);
CREATE INDEX entitlement_reservations_by_character ON entitlement.reservations
    (intended_character_id, reservation_id);

CREATE VIEW entitlement.current_rights AS
SELECT r.*, p.entitlement_type, p.lease_policy, p.post_delivery,
       e.state, e.effective_from, e.effective_until, e.decision_at,
       e.recorded_at, e.revocation_decided_at
FROM entitlement.rights r
JOIN entitlement.product_versions p USING (product_id, product_version)
JOIN entitlement.events e ON e.entitlement_id = r.entitlement_id AND e.revision = r.head;

CREATE FUNCTION entitlement.immutable() RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog AS $fn$
BEGIN
    RAISE EXCEPTION 'immutable entitlement history' USING ERRCODE = '23514';
END;
$fn$;
CREATE FUNCTION entitlement.protect_right() RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog AS $fn$
BEGIN
    IF TG_OP = 'INSERT' AND NEW.head = 1 THEN RETURN NEW; END IF;
    IF TG_OP = 'UPDATE' AND NEW.head - 1 = OLD.head
       AND to_jsonb(NEW) - 'head' = to_jsonb(OLD) - 'head' THEN RETURN NEW; END IF;
    RAISE EXCEPTION 'invalid entitlement binding or head advance' USING ERRCODE = '23514';
END;
$fn$;
CREATE TRIGGER protect_right BEFORE INSERT OR UPDATE OR DELETE ON entitlement.rights
    FOR EACH ROW EXECUTE FUNCTION entitlement.protect_right();

CREATE FUNCTION entitlement.check_append() RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog AS $fn$
DECLARE
    right_row entitlement.rights%ROWTYPE;
    policy entitlement.product_versions%ROWTYPE;
    prior entitlement.events%ROWTYPE;
    binding entitlement.reservations%ROWTYPE;
    in_window boolean;
    valid boolean;
BEGIN
    SELECT * INTO STRICT right_row FROM entitlement.rights r
        WHERE r.entitlement_id = NEW.entitlement_id FOR UPDATE;
    SELECT * INTO STRICT policy FROM entitlement.product_versions p
        WHERE (p.product_id, p.product_version) = (right_row.product_id, right_row.product_version);
    IF NEW.revision > 1 THEN
        SELECT * INTO STRICT prior FROM entitlement.events e
            WHERE e.entitlement_id = NEW.entitlement_id AND e.revision = NEW.revision - 1;
    END IF;
    in_window := prior.effective_from <= NEW.decision_at
        AND (prior.effective_until IS NULL OR NEW.decision_at < prior.effective_until);

    valid := CASE NEW.event_kind
        WHEN 'grant_held' THEN policy.allow_hold AND NEW.state = 'granted'
        WHEN 'grant_active' THEN NEW.state = 'active'
        WHEN 'activate' THEN prior.state = 'granted' AND NEW.state = 'active'
            AND (prior.effective_until IS NULL OR NEW.decision_at < prior.effective_until)
        WHEN 'merge' THEN policy.profile = 'B' AND prior.state = 'active' AND NEW.state = 'active'
            AND NEW.effective_from = CASE WHEN prior.effective_until <= NEW.decision_at
                THEN date_trunc('second', NEW.decision_at) ELSE prior.effective_from END
            AND NEW.effective_until > greatest(prior.effective_until, NEW.effective_from)
            AND prior.effective_until IS NOT NULL
        WHEN 'reserve' THEN policy.profile = 'D' AND prior.state = 'active'
            AND NEW.state = 'reserved' AND in_window
            AND NOT EXISTS (
                SELECT FROM entitlement.reservations r
                WHERE r.entitlement_id = NEW.entitlement_id AND NOT EXISTS (
                    SELECT FROM entitlement.events e WHERE e.reservation_id = r.reservation_id
                        AND e.event_kind IN ('settle_completed','settle_rejected')))
        WHEN 'cancel' THEN policy.profile <> 'B'
            AND prior.state IN ('granted','active','reserved') AND NEW.state = 'cancelled'
        WHEN 'revoke' THEN prior.state IN ('granted','active','reserved') AND NEW.state = 'revoked'
            AND NEW.revocation_decided_at = NEW.decision_at
        WHEN 'settle_completed' THEN policy.profile = 'D' AND NEW.state = CASE prior.state
            WHEN 'reserved' THEN 'consumed' WHEN 'cancelled' THEN 'cancelled' WHEN 'revoked' THEN 'revoked' END
        WHEN 'settle_rejected' THEN policy.profile = 'D' AND NEW.state = CASE prior.state
            WHEN 'reserved' THEN CASE WHEN policy.release_rejected THEN 'active' ELSE 'cancelled' END
            WHEN 'cancelled' THEN 'cancelled' WHEN 'revoked' THEN 'revoked' END
    END;

    IF NEW.event_kind IN ('settle_completed','settle_rejected') THEN
        SELECT * INTO STRICT binding FROM entitlement.reservations r
            WHERE r.entitlement_id = NEW.entitlement_id AND r.reservation_id = NEW.reservation_id;
        valid := valid AND binding.reserve_revision < NEW.revision
            AND NEW.cause_kind = 'character_authority'
            AND NEW.cause_id = binding.character_operation_id
            AND NEW.revocation_decided_at IS NOT DISTINCT FROM prior.revocation_decided_at;
    END IF;

    IF NEW.event_kind IN ('grant_held','grant_active','merge') THEN
        PERFORM FROM entitlement.activation a
        WHERE (a.product_id, a.product_version) = (right_row.product_id, right_row.product_version)
        FOR SHARE;
        valid := valid AND FOUND;
    END IF;
    IF valid IS NOT TRUE
        OR (NEW.revision > 1 AND NEW.revision - 1 <> right_row.head)
        OR (NEW.effective_until IS NULL AND NOT policy.allow_open_end)
        OR (NEW.event_kind NOT IN ('grant_held','grant_active','merge') AND
            (NEW.effective_from, NEW.effective_until) IS DISTINCT FROM
            (prior.effective_from, prior.effective_until))
        OR (policy.profile = 'B' AND (
            extract(year FROM NEW.effective_from AT TIME ZONE 'UTC') NOT BETWEEN -1 AND 9999
            OR extract(year FROM NEW.effective_until AT TIME ZONE 'UTC') NOT BETWEEN -1 AND 9999))
    THEN
        RAISE EXCEPTION 'invalid entitlement transition' USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
END;
$fn$;
CREATE TRIGGER check_append BEFORE INSERT ON entitlement.events
    FOR EACH ROW EXECUTE FUNCTION entitlement.check_append();

CREATE FUNCTION entitlement.check_event_links() RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog AS $fn$
DECLARE
    entry entitlement.events%ROWTYPE;
BEGIN
    SELECT * INTO STRICT entry FROM entitlement.events e WHERE e.entitlement_id = NEW.entitlement_id
        AND e.revision = CASE TG_TABLE_NAME WHEN 'reservations' THEN
            (to_jsonb(NEW)->>'reserve_revision')::bigint ELSE (to_jsonb(NEW)->>'revision')::bigint END;
    IF entry.revision > (SELECT head FROM entitlement.rights WHERE entitlement_id = entry.entitlement_id)
        OR (entry.event_kind IN ('grant_held','grant_active','merge')) <> EXISTS (
            SELECT FROM entitlement.source_events s
            WHERE (s.entitlement_id, s.revision) = (entry.entitlement_id, entry.revision))
        OR EXISTS (
            SELECT FROM entitlement.source_events s
            WHERE (s.entitlement_id, s.revision) = (entry.entitlement_id, entry.revision)
                AND (s.source_kind, s.source_record_id) <> (entry.cause_kind, entry.cause_id))
        OR ((entry.event_kind = 'reserve' OR TG_TABLE_NAME = 'reservations') AND NOT EXISTS (
            SELECT FROM entitlement.reservations r
            JOIN entitlement.rights q USING (entitlement_id)
            WHERE (r.entitlement_id, r.reserve_revision, r.reservation_id) =
                  (entry.entitlement_id, entry.revision, entry.reservation_id)
                AND entry.event_kind = 'reserve'
                AND (q.account_id IS NULL OR q.account_id = r.requesting_account_id)
                AND (q.character_id IS NULL OR q.character_id = r.intended_character_id)))
    THEN
        RAISE EXCEPTION 'unbound entitlement event' USING ERRCODE = '23514';
    END IF;
    RETURN NULL;
END;
$fn$;
CREATE CONSTRAINT TRIGGER check_event_links AFTER INSERT ON entitlement.events
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION entitlement.check_event_links();
CREATE CONSTRAINT TRIGGER check_source_links AFTER INSERT ON entitlement.source_events
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION entitlement.check_event_links();
CREATE CONSTRAINT TRIGGER check_reservation_links AFTER INSERT ON entitlement.reservations
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION entitlement.check_event_links();

CREATE VIEW entitlement.account_history AS
SELECT r.account_id, r.entitlement_id, r.product_id, r.product_version, p.entitlement_type,
       e.revision, e.event_kind, e.state, e.effective_from, e.effective_until, e.decision_at
FROM entitlement.rights r JOIN entitlement.events e USING (entitlement_id)
JOIN entitlement.product_versions p USING (product_id, product_version)
WHERE r.account_id IS NOT NULL;

CREATE VIEW entitlement.historical_character_issuance AS
SELECT r.issued_for_account_id AS account_id, r.entitlement_id, r.product_id,
       r.product_version, p.entitlement_type, e.state, e.effective_from, e.effective_until, e.decision_at
FROM entitlement.rights r JOIN entitlement.events e USING (entitlement_id)
JOIN entitlement.product_versions p USING (product_id, product_version)
WHERE r.issued_for_account_id IS NOT NULL AND e.revision = 1;

CREATE VIEW entitlement.account_reservation_history AS
SELECT r.requesting_account_id AS account_id, r.reservation_id, r.entitlement_id,
       r.reserve_revision, e.revision AS settlement_revision, e.event_kind AS settlement_kind
FROM entitlement.reservations r LEFT JOIN entitlement.events e
    ON e.reservation_id = r.reservation_id AND e.event_kind IN ('settle_completed','settle_rejected');

REVOKE ALL ON SCHEMA @ledger@ FROM PUBLIC;
REVOKE ALL ON ALL TABLES IN SCHEMA @ledger@ FROM PUBLIC;
REVOKE ALL ON ALL FUNCTIONS IN SCHEMA @ledger@ FROM PUBLIC;
$ddl$, 'entitlement.', quote_ident(ledger_schema) || '.'), 'platform_schema.', quote_ident(platform_schema) || '.'),
        '@ledger@', quote_ident(ledger_schema));
    FOREACH relation_name IN ARRAY ARRAY[
        'policy_artifacts', 'product_versions', 'store_units', 'events', 'source_events', 'reservations'
    ] LOOP
        EXECUTE format('CREATE TRIGGER immutable BEFORE UPDATE OR DELETE ON %I.%I
            FOR EACH ROW EXECUTE FUNCTION %I.immutable()', ledger_schema, relation_name, ledger_schema);
    END LOOP;
END;
$migration$;
