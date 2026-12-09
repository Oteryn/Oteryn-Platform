//! Transactional fixture issuer. This module has no live entry point.
use crate::{entitlement_config::EntitlementLedgerFlags, premium};
use oteryn_identity::termination::pending_closure;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool, Row};
use time::OffsetDateTime;
use uuid::Uuid;

#[derive(Clone, Copy)]
enum Target {
    Account(Uuid),
    Character { id: Uuid, beneficiary: Uuid },
}

impl Target {
    fn account(self) -> Uuid {
        match self {
            Self::Account(account)
            | Self::Character {
                beneficiary: account,
                ..
            } => account,
        }
    }
}

struct Grant<'a> {
    product: &'a str,
    version: u64,
    target: Target,
    source: Uuid,
    ordinal: u32,
    starts: Option<i64>,
    seconds: u64,
}

fn append_text(bytes: &mut Vec<u8>, text: &str) -> Result<()> {
    bytes.extend(
        u32::try_from(text.len())
            .map_err(|_| refused())?
            .to_be_bytes(),
    );
    bytes.extend(text.as_bytes());
    Ok(())
}

impl Grant<'_> {
    fn canonical(&self, policy: (Uuid, u64, &[u8])) -> Result<Vec<u8>> {
        let mut bytes = b"oteryn.entitlement.source\0\x01".to_vec();
        bytes.push(3); // admin_grant
        bytes.extend(self.source.as_bytes());
        bytes.extend(self.ordinal.to_be_bytes());
        append_text(&mut bytes, self.product)?;
        bytes.extend(self.version.to_be_bytes());
        bytes.extend(policy.0.as_bytes());
        bytes.extend(policy.1.to_be_bytes());
        bytes.extend(policy.2);
        bytes.push(0); // no Store unit binding
        match self.target {
            Target::Account(id) => {
                bytes.push(1);
                bytes.extend(id.as_bytes());
                bytes.push(0);
            }
            Target::Character { id, beneficiary } => {
                bytes.push(2);
                bytes.extend(id.as_bytes());
                bytes.push(1);
                bytes.extend(beneficiary.as_bytes());
            }
        }
        bytes.extend(1u64.to_be_bytes()); // one economic unit
        bytes.extend(self.seconds.to_be_bytes());
        bytes.push(u8::from(self.starts.is_some()));
        if let Some(starts) = self.starts {
            bytes.extend(starts.to_be_bytes());
        }
        Ok(bytes)
    }
}

fn version(text: &str) -> Option<u64> {
    let value = text.parse::<u64>().ok()?;
    (value != 0 && value.to_string() == text).then_some(value)
}

type Result<T> = std::result::Result<T, sqlx::Error>;

fn refused() -> sqlx::Error {
    sqlx::Error::Protocol("fixture entitlement refused".into())
}

#[derive(Debug, PartialEq, Eq)]
struct ResultingRight {
    entitlement_id: Uuid,
    revision: i64,
    effective_from: OffsetDateTime,
    effective_until: Option<OffsetDateTime>,
}

async fn authority_lock(tx: &mut PgConnection, account: Uuid) -> Result<()> {
    sqlx::query("INSERT INTO profile_b_authority(account_id) VALUES ($1) ON CONFLICT DO NOTHING")
        .bind(account)
        .execute(&mut *tx)
        .await?;
    sqlx::query("SELECT FROM profile_b_authority WHERE account_id = $1 FOR UPDATE")
        .bind(account)
        .fetch_one(tx)
        .await?;
    Ok(())
}

async fn hint(
    tx: &mut PgConnection,
    account: Uuid,
    product: &str,
    version: i64,
    revision: i64,
) -> Result<()> {
    let previous: i64 = sqlx::query_scalar(
        "SELECT coalesce(max(lifecycle_revision), 0)
        FROM profile_b_changes WHERE account_id = $1 AND product_id = $2 AND product_version = $3",
    )
    .bind(account)
    .bind(product)
    .bind(version)
    .fetch_one(&mut *tx)
    .await?;
    if previous.checked_add(1) != Some(revision) {
        return Err(refused());
    }
    sqlx::query_scalar::<_, i64>("WITH next AS (
        UPDATE profile_b_change_head SET position = position + 1 WHERE singleton RETURNING position
    ) INSERT INTO profile_b_changes(position, account_id, product_id, product_version, lifecycle_revision)
      SELECT position, $1, $2, $3, $4 FROM next RETURNING position")
        .bind(account).bind(product).bind(version).bind(revision)
        .fetch_one(tx).await?;
    Ok(())
}

async fn issue(
    pool: &PgPool,
    flags: EntitlementLedgerFlags,
    caller: Uuid,
    grant: &Grant<'_>,
) -> Result<ResultingRight> {
    if caller != grant.target.account() {
        return Err(refused());
    }
    let mut tx = pool.begin().await?;
    oteryn_db::mutation_budget(&mut tx).await?;
    let status: String = sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1 FOR SHARE")
        .bind(caller)
        .fetch_one(&mut *tx)
        .await?;
    let policy = sqlx::query(
        "SELECT profile, artifact_id, artifact_revision::text, artifact_digest
        FROM product_versions WHERE product_id = $1 AND product_version = $2::text::numeric",
    )
    .bind(grant.product)
    .bind(grant.version.to_string())
    .fetch_one(&mut *tx)
    .await?;
    let digest: Vec<u8> = policy.get("artifact_digest");
    let bytes = grant.canonical((
        policy.get("artifact_id"),
        version(policy.get("artifact_revision")).ok_or_else(refused)?,
        &digest,
    ))?;
    let request_digest = Sha256::digest(&bytes).to_vec();
    let is_b = policy.get::<&str, _>("profile") == "B";
    // The fixture has no live eligibility authority. Restrict fixture issuance to
    // its resolved account and serialize the source before inspecting its outcome.
    let key = i64::from_be_bytes(grant.source.as_u64_pair().0.to_be_bytes());
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(key)
        .execute(&mut *tx)
        .await?;
    if let Some(replay) = sqlx::query(
        "SELECT e.* FROM source_events s JOIN events e
        USING (entitlement_id, revision) JOIN rights r USING (entitlement_id)
        WHERE s.source_kind = 'admin_grant' AND s.source_record_id = $1
          AND s.source_unit = $2 AND coalesce(r.account_id, r.issued_for_account_id) = $3",
    )
    .bind(grant.source)
    .bind(i64::from(grant.ordinal))
    .bind(caller)
    .fetch_optional(&mut *tx)
    .await?
    {
        if replay.get::<Vec<u8>, _>("request_bytes") != bytes
            || replay.get::<Vec<u8>, _>("request_digest") != request_digest
        {
            return Err(refused());
        }
        return Ok(result_from(&replay));
    }
    if !flags.enabled()
        || status != "active"
        || !(1..=86_400).contains(&grant.seconds)
        || pending_closure(&mut *tx, caller).await?
    {
        return Err(refused());
    }

    sqlx::query("SELECT FROM activation WHERE product_id = $1 AND product_version = $2::text::numeric FOR SHARE")
        .bind(grant.product).bind(grant.version.to_string()).fetch_one(&mut *tx).await?;
    let mut prior = None;
    if is_b {
        authority_lock(&mut tx, caller).await?;
        prior = sqlx::query(
            "SELECT c.*, c.product_version::text AS product_version_text FROM rights r JOIN current_rights c USING (entitlement_id)
            WHERE r.profile = 'B' AND r.account_id = $1 AND r.product_id = $2
              AND r.product_version = $3::text::numeric FOR UPDATE OF r",
        )
        .bind(caller)
        .bind(grant.product)
        .bind(grant.version.to_string())
        .fetch_optional(&mut *tx)
        .await?;
    }
    let decision: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut *tx)
        .await?;
    let now = decision.unix_timestamp();
    let (id, revision, kind, start, extension_base) = if let Some(prior) = prior {
        if prior.get::<&str, _>("state") != "active" || grant.starts.is_some() {
            return Err(refused());
        }
        let until: OffsetDateTime = prior
            .get::<Option<_>, _>("effective_until")
            .ok_or_else(refused)?;
        let until = until.unix_timestamp();
        let start: OffsetDateTime = prior.get("effective_from");
        let revision = prior
            .get::<i64, _>("head")
            .checked_add(1)
            .ok_or_else(refused)?;
        (
            prior.get("entitlement_id"),
            revision,
            "merge",
            if now >= until {
                now
            } else {
                start.unix_timestamp()
            },
            now.max(until),
        )
    } else {
        let (account, character, beneficiary) = match grant.target {
            Target::Account(id) => (Some(id), None, None),
            Target::Character { id, beneficiary } => (None, Some(id), Some(beneficiary)),
        };
        let id: Uuid = sqlx::query_scalar("INSERT INTO rights
            (product_id, product_version, profile, scope, allow_open_end, account_id, character_id, issued_for_account_id)
            SELECT product_id, product_version, profile, scope, allow_open_end, $3, $4, $5
            FROM product_versions WHERE product_id = $1 AND product_version = $2::text::numeric
            RETURNING entitlement_id")
            .bind(grant.product).bind(grant.version.to_string())
            .bind(account).bind(character).bind(beneficiary).fetch_one(&mut *tx).await?;
        let start = grant.starts.unwrap_or(now);
        if is_b && start < now {
            return Err(refused());
        }
        (id, 1, "grant_active", start, start)
    };
    let end = extension_base
        .checked_add(i64::try_from(grant.seconds).map_err(|_| refused())?)
        .filter(|end| {
            end.checked_sub(now)
                .is_some_and(|horizon| horizon <= 7 * 86_400)
        })
        .ok_or_else(refused)?;
    if is_b {
        let product = premium::profile_b::Product {
            id: grant.product.into(),
            version: i64::try_from(grant.version).map_err(|_| refused())?,
        };
        let record = premium::profile_b::Record {
            id,
            revoked: false,
            revision,
            from: start,
            until: Some(end),
            lease_policy: "oteryn.profile_b.lease.v1".into(),
        };
        premium::wire::authority(
            &[(&product, Some(&record))],
            now,
            1,
            caller,
            &"a".repeat(32),
            &"b".repeat(40),
        )
        .map_err(|_| refused())?;
    }
    let result = sqlx::query(
        "INSERT INTO events
        (entitlement_id, revision, operation_id, request_bytes, request_digest, event_kind, state,
         effective_from, effective_until, cause_kind, cause_id, decision_at)
        VALUES ($1,$2,uuidv7(),$3,$4,$5,'active',$6,$7,'admin_grant',$8,$9)
        RETURNING entitlement_id, revision, effective_from, effective_until",
    )
    .bind(id)
    .bind(revision)
    .bind(bytes)
    .bind(request_digest)
    .bind(kind)
    .bind(OffsetDateTime::from_unix_timestamp(start).map_err(|_| refused())?)
    .bind(OffsetDateTime::from_unix_timestamp(end).map_err(|_| refused())?)
    .bind(grant.source)
    .bind(decision)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO source_events
        (source_kind, source_record_id, source_unit, entitlement_id, revision, product_id, product_version)
        VALUES ('admin_grant',$1,$2,$3,$4,$5,$6::text::numeric)")
        .bind(grant.source).bind(i64::from(grant.ordinal)).bind(id).bind(revision)
        .bind(grant.product).bind(grant.version.to_string()).execute(&mut *tx).await?;
    if revision > 1 {
        sqlx::query("UPDATE rights SET head = $2 WHERE entitlement_id = $1")
            .bind(id)
            .bind(revision)
            .execute(&mut *tx)
            .await?;
    }
    if is_b {
        hint(
            &mut tx,
            caller,
            grant.product,
            i64::try_from(grant.version).map_err(|_| refused())?,
            revision,
        )
        .await?;
    }
    tx.commit().await?;
    Ok(result_from(&result))
}

fn result_from(row: &sqlx::postgres::PgRow) -> ResultingRight {
    ResultingRight {
        entitlement_id: row.get("entitlement_id"),
        revision: row.get("revision"),
        effective_from: row.get("effective_from"),
        effective_until: row.get("effective_until"),
    }
}

struct Database {
    pool: PgPool,
    admin: PgPool,
    platform: String,
    ledger: String,
}

impl Database {
    async fn create() -> Result<Option<Self>> {
        Self::create_for(false).await
    }

    async fn create_for(closure: bool) -> Result<Option<Self>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            return Ok(None);
        };
        let admin = PgPool::connect(&url).await?;
        let platform = format!("ent1_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {platform}")))
            .execute(&admin)
            .await?;
        let ledger = sqlx::query_scalar::<_, String>("SELECT 'entitlement_' || md5($1)")
            .bind(&platform)
            .fetch_one(&admin)
            .await?;
        let pool = Self::connect(&url, format!("{platform}, {ledger}")).await?;
        if closure {
            oteryn_db::migrate(&pool)
                .await
                .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
        } else {
            for ddl in [
                include_str!("../../../migrations/20261105155256_t03_accounts.sql"),
                include_str!("../../../migrations/20261105160200_t28_catalog.sql"),
                include_str!("../../../migrations/20261105220225_t09b_account_terminations.sql"),
                include_str!("../../../migrations/20261105160000_t27_premium_ledger.sql"),
                include_str!("../../../migrations/20261115100002_profile_b_authority_wire.sql"),
                include_str!("../../../migrations/20261208161000_ent_1_generic_entitlement.sql"),
            ] {
                sqlx::raw_sql(ddl).execute(&pool).await?;
            }
        }
        sqlx::query(
            "CREATE TABLE fixture_delivery_intents (delivery_operation_id uuid PRIMARY KEY,
            authority_operation_id uuid NOT NULL UNIQUE, envelope bytea NOT NULL,
            digest bytea NOT NULL CHECK (digest = sha256(envelope)))",
        )
        .execute(&pool)
        .await?;
        sqlx::query("CREATE TABLE fixture_delivery_receipts (
            authority_operation_id uuid PRIMARY KEY REFERENCES fixture_delivery_intents(authority_operation_id),
            completed boolean NOT NULL)")
            .execute(&pool).await?;
        Ok(Some(Self {
            pool,
            admin,
            platform,
            ledger,
        }))
    }

    async fn connect(url: &str, path: String) -> Result<PgPool> {
        sqlx::postgres::PgPoolOptions::new()
            .after_connect(move |connection, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path', $1, false)")
                        .bind(path)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(url)
            .await
    }

    async fn close(self) -> Result<()> {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.platform).await?;
        self.admin.close().await;
        Ok(())
    }

    async fn account(&self) -> Result<Uuid> {
        sqlx::query_scalar(
            "INSERT INTO accounts (email, password_hash, status, locale)
            VALUES ($1, 'fixture-deactivated-password', 'active', 'en') RETURNING id",
        )
        .bind(format!("{}@staging.invalid", Uuid::now_v7()))
        .fetch_one(&self.pool)
        .await
    }

    async fn register(
        &self,
        product: &str,
        version: u64,
        profile: &str,
        scope: &str,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let artifact = Uuid::now_v7();
        let policy = format!("{product}@{version}/{profile}/{scope}/deny_future_use");
        let digest = Sha256::digest(policy.as_bytes()).to_vec();
        sqlx::query("INSERT INTO policy_artifacts VALUES ($1,1,$2,$3)")
            .bind(artifact)
            .bind(&digest)
            .bind(policy.as_bytes())
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO product_versions
            (product_id,product_version,entitlement_type,profile,scope,allow_open_end,allow_hold,
             release_rejected,lease_policy,post_delivery,artifact_id,artifact_revision,artifact_digest)
             VALUES ($1,$2::text::numeric,$3,$4,$5,false,false,false,$6,'deny_future_use',$7,1,$8)")
            .bind(product).bind(version.to_string())
            .bind(match profile { "A" => "badge", "B" => "premium", "D" => "service", _ => "item" })
            .bind(profile).bind(scope).bind((profile == "B").then_some("oteryn.profile_b.lease.v1"))
            .bind(artifact).bind(digest).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO activation VALUES ($1,$2::text::numeric)")
            .bind(product)
            .bind(version.to_string())
            .execute(&mut *tx)
            .await?;
        tx.commit().await
    }
}

fn enabled() -> EntitlementLedgerFlags {
    EntitlementLedgerFlags::from_lookup(|_| Some("true".into()))
}

#[tokio::test]
async fn version_and_target_constraints_with_scoped_history() -> Result<()> {
    let Some(db) = Database::create().await? else {
        eprintln!("SKIPPED entitlement test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    for value in [1, (1 << 53) - 1, 1 << 53, 1 << 63, u64::MAX] {
        let decimal = value.to_string();
        assert_eq!(version(&decimal), Some(value));
        db.register("oteryn.fixture_badge", value, "A", "account")
            .await?;
        let read: String = sqlx::query_scalar("SELECT product_version::text FROM product_versions WHERE product_version = $1::text::numeric")
            .bind(&decimal).fetch_one(&db.pool).await?;
        assert_eq!(read, decimal);
    }
    for alias in [
        "0",
        "01",
        "+1",
        "-1",
        " 1",
        "1 ",
        "1.0",
        "18446744073709551616",
    ] {
        assert_eq!(version(alias), None);
    }
    assert!(
        db.register("oteryn.fixture_time", 1 << 53, "B", "account")
            .await
            .is_err()
    );
    assert!(
        db.register("oteryn.premium_time", 1, "A", "account")
            .await
            .is_err()
    );
    db.register("oteryn.fixture_item", 1, "C", "character")
        .await?;
    let account = db.account().await?;
    let other = db.account().await?;
    let badge = Grant {
        product: "oteryn.fixture_badge",
        version: u64::MAX,
        target: Target::Account(account),
        source: Uuid::now_v7(),
        ordinal: 0,
        starts: None,
        seconds: 600,
    };
    assert!(
        issue(&db.pool, EntitlementLedgerFlags::default(), account, &badge)
            .await
            .is_err()
    );
    let badge = issue(&db.pool, enabled(), account, &badge).await?;
    let character = Uuid::now_v7();
    let grant = Grant {
        product: "oteryn.fixture_item",
        version: 1,
        target: Target::Character {
            id: character,
            beneficiary: account,
        },
        source: Uuid::now_v7(),
        ordinal: 0,
        starts: None,
        seconds: 600,
    };
    let item = issue(&db.pool, enabled(), account, &grant).await?;
    assert!(issue(&db.pool, enabled(), other, &grant).await.is_err());
    let history: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT entitlement_id, to_jsonb(h)::text
        FROM historical_character_issuance h WHERE account_id = $1 ORDER BY entitlement_id",
    )
    .bind(account)
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].0, item.entitlement_id);
    assert!(!history[0].1.contains(&character.to_string()));
    let account_history: Vec<Uuid> = sqlx::query_scalar(
        "SELECT entitlement_id FROM account_history
        WHERE account_id = $1 ORDER BY entitlement_id, revision",
    )
    .bind(account)
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(account_history, [badge.entitlement_id]);
    assert!(
        sqlx::query("UPDATE events SET cause_id = uuidv7()")
            .execute(&db.pool)
            .await
            .is_err()
    );
    db.close().await
}

#[tokio::test]
async fn profile_b_parallel_first_and_repeat_keep_one_slot_and_original_replay() -> Result<()> {
    let Some(db) = Database::create().await? else {
        eprintln!("SKIPPED entitlement test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    db.register("oteryn.fixture_time", 1, "B", "account")
        .await?;
    let account = db.account().await?;
    let first = Grant {
        product: "oteryn.fixture_time",
        version: 1,
        target: Target::Account(account),
        source: Uuid::now_v7(),
        ordinal: 0,
        starts: None,
        seconds: 90,
    };
    let second = Grant {
        source: Uuid::now_v7(),
        ..first
    };
    let (one, two) = tokio::join!(
        issue(&db.pool, enabled(), account, &first),
        issue(&db.pool, enabled(), account, &second)
    );
    let (one, two) = (one?, two?);
    assert_eq!(one.entitlement_id, two.entitlement_id);
    assert_eq!(one.effective_from, two.effective_from);
    assert_eq!(one.revision + two.revision, 3);
    assert_eq!(
        (one.effective_until.ok_or_else(refused)? - two.effective_until.ok_or_else(refused)?)
            .abs()
            .whole_seconds(),
        90
    );
    let changes: Vec<i64> =
        sqlx::query_scalar("SELECT lifecycle_revision FROM profile_b_changes ORDER BY position")
            .fetch_all(&db.pool)
            .await?;
    assert_eq!(changes, [1, 2]);
    sqlx::query("ALTER TABLE profile_b_changes ADD CONSTRAINT reject_fixture_hint CHECK (lifecycle_revision < 3)")
        .execute(&db.pool).await?;
    let third = Grant {
        source: Uuid::now_v7(),
        ..first
    };
    assert!(issue(&db.pool, enabled(), account, &third).await.is_err());
    let durable: (i64, i64, i64) = sqlx::query_as(
        "SELECT head,
        (SELECT count(*) FROM source_events), (SELECT position FROM profile_b_change_head)
        FROM rights WHERE entitlement_id = $1",
    )
    .bind(one.entitlement_id)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(durable, (2, 2, 2));
    sqlx::query("ALTER TABLE profile_b_changes DROP CONSTRAINT reject_fixture_hint")
        .execute(&db.pool)
        .await?;
    sqlx::query("UPDATE accounts SET status = 'closed' WHERE id = $1")
        .bind(account)
        .execute(&db.pool)
        .await?;
    assert_eq!(
        issue(&db.pool, EntitlementLedgerFlags::default(), account, &first).await?,
        one
    );
    assert!(
        issue(
            &db.pool,
            enabled(),
            account,
            &Grant {
                seconds: 91,
                ..first
            }
        )
        .await
        .is_err()
    );
    let head: i64 = sqlx::query_scalar("SELECT position FROM profile_b_change_head")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(head, 2);
    db.close().await
}

#[derive(Clone, Copy)]
struct DeliveryContext {
    account: Uuid,
    character: Uuid,
    world: Uuid,
    channel: Uuid,
}

impl DeliveryContext {
    fn canonical(self) -> Vec<u8> {
        let mut bytes = b"oteryn.entitlement.fixture.delivery\0\x01".to_vec();
        for id in [self.account, self.character, self.world, self.channel] {
            bytes.extend(id.as_bytes());
        }
        bytes
    }
}

struct Operation {
    right: Uuid,
    revision: i64,
    version: u64,
    delivery: Uuid,
    authority: Uuid,
    context: DeliveryContext,
    service: &'static str,
    service_version: u64,
}

impl Operation {
    fn envelope(&self) -> Result<Vec<u8>> {
        let mut bytes = self.context.canonical();
        for id in [self.right, self.delivery, self.authority] {
            bytes.extend(id.as_bytes());
        }
        bytes.extend(self.revision.to_be_bytes());
        bytes.extend(self.version.to_be_bytes());
        append_text(&mut bytes, self.service)?;
        bytes.extend(self.service_version.to_be_bytes());
        Ok(bytes)
    }

    async fn bind_intent(&self, tx: &mut PgConnection) -> Result<()> {
        let bytes = self.envelope()?;
        let digest = Sha256::digest(&bytes).to_vec();
        sqlx::query(
            "INSERT INTO fixture_delivery_intents VALUES ($1,$2,$3,$4)
            ON CONFLICT (delivery_operation_id) DO NOTHING",
        )
        .bind(self.delivery)
        .bind(self.authority)
        .bind(&bytes)
        .bind(&digest)
        .execute(&mut *tx)
        .await?;
        self.match_intent(tx).await
    }

    async fn match_intent(&self, tx: &mut PgConnection) -> Result<()> {
        let bytes = self.envelope()?;
        let digest = Sha256::digest(&bytes).to_vec();
        let matches: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM fixture_delivery_intents
            WHERE delivery_operation_id = $1 AND authority_operation_id = $2 AND envelope = $3
                AND digest = $4)",
        )
        .bind(self.delivery)
        .bind(self.authority)
        .bind(bytes)
        .bind(digest)
        .fetch_one(tx)
        .await?;
        if matches { Ok(()) } else { Err(refused()) }
    }
}

async fn lock_head(
    tx: &mut PgConnection,
    account: Uuid,
    right: Uuid,
) -> Result<sqlx::postgres::PgRow> {
    sqlx::query("SELECT FROM accounts WHERE id = $1 FOR SHARE")
        .bind(account)
        .fetch_one(&mut *tx)
        .await?;
    sqlx::query(
        "SELECT c.*, c.product_version::text AS product_version_text FROM rights r JOIN current_rights c USING (entitlement_id)
        WHERE r.entitlement_id = $1 AND r.account_id = $2 FOR UPDATE OF r",
    )
    .bind(right)
    .bind(account)
    .fetch_one(tx)
    .await
}

struct Lifecycle<'a> {
    id: Uuid,
    expected: i64,
    kind: &'a str,
    next: &'a str,
    reservation: Option<Uuid>,
    cause: (&'a str, Uuid),
    intent: &'a [u8],
}

impl Lifecycle<'_> {
    async fn append(
        &self,
        tx: &mut PgConnection,
        head: &sqlx::postgres::PgRow,
    ) -> Result<ResultingRight> {
        let right: Uuid = head.get("entitlement_id");
        let mut bytes = b"oteryn.entitlement.lifecycle\0\x01".to_vec();
        append_text(&mut bytes, self.kind)?;
        bytes.extend(right.as_bytes());
        bytes.extend(self.expected.to_be_bytes());
        append_text(&mut bytes, self.cause.0)?;
        bytes.extend(self.cause.1.as_bytes());
        bytes.extend(
            u32::try_from(self.intent.len())
                .map_err(|_| refused())?
                .to_be_bytes(),
        );
        bytes.extend(self.intent);
        let digest = Sha256::digest(&bytes).to_vec();
        if let Some(row) =
            sqlx::query("SELECT * FROM events WHERE operation_id = $1 AND entitlement_id = $2")
                .bind(self.id)
                .bind(right)
                .fetch_optional(&mut *tx)
                .await?
        {
            if row.get::<Vec<u8>, _>("request_bytes") != bytes
                || row.get::<Vec<u8>, _>("request_digest") != digest
            {
                return Err(refused());
            }
            return Ok(result_from(&row));
        }
        if self.expected != head.get::<i64, _>("head") {
            return Err(refused());
        }
        let revision = self.expected.checked_add(1).ok_or_else(refused)?;
        let row = sqlx::query("WITH decision AS MATERIALIZED (SELECT clock_timestamp() AS decision_at)
            INSERT INTO events (entitlement_id,revision,operation_id,request_bytes,request_digest,event_kind,state,
            effective_from,effective_until,reservation_id,cause_kind,cause_id,decision_at,revocation_decided_at)
            SELECT $1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,decision_at,
                CASE WHEN $6 = 'revoke' THEN decision_at ELSE $13 END FROM decision
            RETURNING entitlement_id, revision, effective_from, effective_until")
            .bind(right).bind(revision).bind(self.id).bind(bytes).bind(digest)
            .bind(self.kind).bind(self.next)
            .bind(head.get::<OffsetDateTime, _>("effective_from"))
            .bind(head.get::<Option<OffsetDateTime>, _>("effective_until"))
            .bind(self.reservation).bind(self.cause.0).bind(self.cause.1)
            .bind(head.get::<Option<OffsetDateTime>, _>("revocation_decided_at"))
            .fetch_one(&mut *tx).await?;
        sqlx::query("UPDATE rights SET head = $2 WHERE entitlement_id = $1")
            .bind(right)
            .bind(revision)
            .execute(tx)
            .await?;
        Ok(result_from(&row))
    }
}

async fn reserve(
    pool: &PgPool,
    flags: EntitlementLedgerFlags,
    operation: &Operation,
    reservation: Uuid,
) -> Result<()> {
    let mut tx = pool.begin().await?;
    oteryn_db::mutation_budget(&mut tx).await?;
    let head = lock_head(&mut tx, operation.context.account, operation.right).await?;
    if version(head.get("product_version_text")) != Some(operation.version) {
        return Err(refused());
    }
    let intent = operation.envelope()?;
    let existing: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT FROM events WHERE operation_id = $1)")
            .bind(reservation)
            .fetch_one(&mut *tx)
            .await?;
    if !existing {
        let active: bool =
            sqlx::query_scalar("SELECT status = 'active' FROM accounts WHERE id = $1")
                .bind(operation.context.account)
                .fetch_one(&mut *tx)
                .await?;
        if !flags.enabled()
            || !active
            || pending_closure(&mut *tx, operation.context.account).await?
        {
            return Err(refused());
        }
    }
    let result = Lifecycle {
        id: reservation,
        expected: operation.revision - 1,
        kind: "reserve",
        next: "reserved",
        reservation: Some(reservation),
        cause: ("fixture_use", operation.delivery),
        intent: &intent,
    }
    .append(&mut tx, &head)
    .await?;
    operation.bind_intent(&mut tx).await?;
    sqlx::query(
        "INSERT INTO reservations (reservation_id, entitlement_id, reserve_revision,
        requesting_account_id, intended_character_id, service_key, service_version,
        delivery_operation_id, character_operation_id)
        VALUES ($1,$2,$3,$4,$5,$6,$7::text::numeric,$8,$9) ON CONFLICT (reservation_id) DO NOTHING",
    )
    .bind(reservation)
    .bind(operation.right)
    .bind(result.revision)
    .bind(operation.context.account)
    .bind(operation.context.character)
    .bind(operation.service)
    .bind(operation.service_version.to_string())
    .bind(operation.delivery)
    .bind(operation.authority)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

async fn settle_completed(
    pool: &PgPool,
    operation: &Operation,
    reservation: Uuid,
    id: Uuid,
    expected: i64,
) -> Result<ResultingRight> {
    let mut tx = pool.begin().await?;
    oteryn_db::mutation_budget(&mut tx).await?;
    let head = lock_head(&mut tx, operation.context.account, operation.right).await?;
    operation.match_intent(&mut tx).await?;
    let completed: bool = sqlx::query_scalar(
        "SELECT completed FROM fixture_delivery_receipts WHERE authority_operation_id = $1",
    )
    .bind(operation.authority)
    .fetch_one(&mut *tx)
    .await?;
    if !completed {
        return Err(refused());
    }
    let next = match head.get::<&str, _>("state") {
        "reserved" | "consumed" => "consumed",
        "revoked" => "revoked",
        "cancelled" => "cancelled",
        _ => return Err(refused()),
    };
    let mut intent = operation.envelope()?;
    intent.extend(reservation.as_bytes());
    let result = Lifecycle {
        id,
        expected,
        kind: "settle_completed",
        next,
        reservation: Some(reservation),
        cause: ("character_authority", operation.authority),
        intent: &intent,
    }
    .append(&mut tx, &head)
    .await?;
    tx.commit().await?;
    Ok(result)
}

#[tokio::test]
async fn correlated_profile_d_completion_survives_revocation() -> Result<()> {
    let Some(db) = Database::create().await? else {
        eprintln!("SKIPPED entitlement test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    db.register("oteryn.fixture_service", 1, "D", "account")
        .await?;
    let account = db.account().await?;
    let grant = Grant {
        product: "oteryn.fixture_service",
        version: 1,
        target: Target::Account(account),
        source: Uuid::now_v7(),
        ordinal: 0,
        starts: None,
        seconds: 90,
    };
    let right = issue(&db.pool, enabled(), account, &grant).await?;
    let operation = Operation {
        right: right.entitlement_id,
        revision: 2,
        version: 1,
        delivery: Uuid::now_v7(),
        authority: Uuid::now_v7(),
        service: "fixture.service",
        service_version: 1,
        context: DeliveryContext {
            account,
            character: Uuid::now_v7(),
            world: Uuid::now_v7(),
            channel: Uuid::now_v7(),
        },
    };
    let reservation = Uuid::now_v7();
    assert!(
        reserve(
            &db.pool,
            EntitlementLedgerFlags::default(),
            &operation,
            reservation
        )
        .await
        .is_err()
    );
    reserve(&db.pool, enabled(), &operation, reservation).await?;
    reserve(
        &db.pool,
        EntitlementLedgerFlags::default(),
        &operation,
        reservation,
    )
    .await?;
    let mut tx = db.pool.begin().await?;
    oteryn_db::mutation_budget(&mut tx).await?;
    let head = lock_head(&mut tx, account, right.entitlement_id).await?;
    let cause = Uuid::now_v7();
    Lifecycle {
        id: Uuid::now_v7(),
        expected: 2,
        kind: "revoke",
        next: "revoked",
        reservation: None,
        cause: ("fixture_commercial", cause),
        intent: &[],
    }
    .append(&mut tx, &head)
    .await?;
    tx.commit().await?;
    let altered = Operation {
        context: DeliveryContext {
            character: Uuid::now_v7(),
            ..operation.context
        },
        ..operation
    };
    let settlement = Uuid::now_v7();
    assert!(
        settle_completed(&db.pool, &altered, reservation, settlement, 3)
            .await
            .is_err()
    );
    assert!(
        settle_completed(&db.pool, &operation, reservation, settlement, 3)
            .await
            .is_err()
    );
    sqlx::query("INSERT INTO fixture_delivery_receipts VALUES ($1,true)")
        .bind(operation.authority)
        .execute(&db.pool)
        .await?;
    assert!(
        settle_completed(&db.pool, &altered, reservation, settlement, 3)
            .await
            .is_err()
    );
    let settled = settle_completed(&db.pool, &operation, reservation, settlement, 3).await?;
    assert_eq!(settled.revision, 4);
    assert_eq!(settled.effective_until, right.effective_until);
    assert_eq!(
        settle_completed(&db.pool, &operation, reservation, settlement, 3).await?,
        settled
    );
    assert!(
        settle_completed(&db.pool, &operation, reservation, Uuid::now_v7(), 4)
            .await
            .is_err()
    );
    let head: (String, bool) = sqlx::query_as(
        "SELECT state, revocation_decided_at IS NOT NULL
        FROM current_rights WHERE entitlement_id = $1",
    )
    .bind(right.entitlement_id)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(head, ("revoked".into(), true));
    let export: Vec<String> = sqlx::query_scalar(
        "SELECT to_jsonb(h)::text FROM account_reservation_history h
        WHERE account_id = $1 ORDER BY reservation_id, settlement_revision",
    )
    .bind(account)
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(export.len(), 1);
    assert!(!export[0].contains(&operation.context.character.to_string()));
    db.close().await
}

#[tokio::test]
async fn profile_b_scheduled_extension_and_expired_restart() -> Result<()> {
    let Some(db) = Database::create().await? else {
        eprintln!("SKIPPED entitlement test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    db.register("oteryn.fixture_time", 1, "B", "account")
        .await?;
    let scheduled_account = db.account().await?;
    let account = db.account().await?;
    let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&db.pool)
        .await?;
    let scheduled = Grant {
        product: "oteryn.fixture_time",
        version: 1,
        target: Target::Account(scheduled_account),
        source: Uuid::now_v7(),
        ordinal: 0,
        starts: Some(now.unix_timestamp() + 600),
        seconds: 60,
    };
    let first = issue(&db.pool, enabled(), scheduled_account, &scheduled).await?;
    let second = issue(
        &db.pool,
        enabled(),
        scheduled_account,
        &Grant {
            source: Uuid::now_v7(),
            starts: None,
            ..scheduled
        },
    )
    .await?;
    assert_eq!(first.entitlement_id, second.entitlement_id);
    assert_eq!(first.effective_from, second.effective_from);
    assert_eq!(
        second.effective_until.ok_or_else(refused)? - first.effective_until.ok_or_else(refused)?,
        time::Duration::seconds(60)
    );

    let expiring = Grant {
        target: Target::Account(account),
        source: Uuid::now_v7(),
        starts: None,
        seconds: 1,
        ..scheduled
    };
    let original = issue(&db.pool, enabled(), account, &expiring).await?;
    sqlx::query("SELECT pg_sleep(1)").execute(&db.pool).await?;
    let renewed = issue(
        &db.pool,
        enabled(),
        account,
        &Grant {
            source: Uuid::now_v7(),
            seconds: 600,
            ..expiring
        },
    )
    .await?;
    assert_eq!(renewed.entitlement_id, original.entitlement_id);
    assert!(renewed.effective_from >= original.effective_until.ok_or_else(refused)?);
    assert_eq!(
        issue(&db.pool, enabled(), account, &expiring).await?,
        original
    );
    let mut tx = db.pool.begin().await?;
    oteryn_db::mutation_budget(&mut tx).await?;
    sqlx::query("SELECT FROM accounts WHERE id = $1 FOR SHARE")
        .bind(account)
        .fetch_one(&mut *tx)
        .await?;
    authority_lock(&mut tx, account).await?;
    let head = lock_head(&mut tx, account, renewed.entitlement_id).await?;
    let revoked = Lifecycle {
        id: Uuid::now_v7(),
        expected: 2,
        kind: "revoke",
        next: "revoked",
        reservation: None,
        cause: ("fixture_commercial", Uuid::now_v7()),
        intent: &[],
    }
    .append(&mut tx, &head)
    .await?;
    hint(&mut tx, account, expiring.product, 1, revoked.revision).await?;
    tx.commit().await?;
    assert!(
        issue(
            &db.pool,
            enabled(),
            account,
            &Grant {
                source: Uuid::now_v7(),
                ..expiring
            }
        )
        .await
        .is_err()
    );
    let revision: i64 = sqlx::query_scalar(
        "SELECT max(lifecycle_revision) FROM profile_b_changes
        WHERE account_id = $1",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(revision, 3);
    db.close().await
}

#[tokio::test]
async fn runtime_role_cannot_write_ledger_or_execute_trigger_functions() -> Result<()> {
    let Some(db) = Database::create().await? else {
        eprintln!("SKIPPED entitlement test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let mut tx = db.admin.begin().await?;
    oteryn_db::mutation_budget(&mut tx).await?;
    let runtime = format!("ent1_runtime_{}", Uuid::now_v7().simple());
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE ROLE {runtime} NOLOGIN; SET LOCAL ROLE {runtime}"
    )))
    .execute(&mut *tx)
    .await?;
    let privileges: (bool, bool, bool) = sqlx::query_as("SELECT has_schema_privilege($1::text, 'USAGE'),
        has_table_privilege((SELECT c.oid FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE n.nspname = $1 AND c.relname = 'rights'), 'INSERT, UPDATE, DELETE, TRUNCATE'),
        has_function_privilege((SELECT p.oid FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
            WHERE n.nspname = $1 AND p.proname = 'check_append'), 'EXECUTE')")
        .bind(&db.ledger)
        .fetch_one(&mut *tx).await?;
    assert_eq!(privileges, (false, false, false));
    tx.rollback().await?;
    db.close().await
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StoreEffect {
    unit_kind: String,
    grant_key: String,
    grant_revision: String,
    max_unit_quantity: u16,
}

fn canonical_catalog_fragment(value: &impl serde::Serialize) -> Result<Vec<u8>> {
    use oteryn_internal_api::canonical;
    let raw = serde_json::to_vec(value).map_err(|_| refused())?;
    let decoded = canonical::decode(&raw, raw.len(), 8).map_err(|_| refused())?;
    canonical::encode(&decoded).map_err(|_| refused())
}

async fn enroll_unit(
    tx: &mut PgConnection,
    revision: &str,
    offer_key: &str,
    unit_index: u16,
) -> Result<()> {
    let row = sqlx::query(
        "SELECT i.canonical_bytes AS import_bytes, o.canonical_bytes AS offer_bytes
        FROM store_price_list_imports i JOIN store_offers o USING (catalog_revision)
        WHERE catalog_revision = $1 AND offer_key = $2",
    )
    .bind(revision)
    .bind(offer_key)
    .fetch_one(&mut *tx)
    .await?;
    let import: &[u8] = row.get("import_bytes");
    let catalog = crate::catalog::Catalog::parse(import).map_err(|_| refused())?;
    if format!("{:x}", Sha256::digest(import)) != revision
        || catalog.revision() != revision
        || catalog.canonical_bytes() != import
    {
        return Err(refused());
    }
    let offer = catalog
        .offers()
        .iter()
        .find(|offer| offer.offer_key == offer_key)
        .ok_or_else(refused)?;
    if canonical_catalog_fragment(offer)? != row.get::<&[u8], _>("offer_bytes") {
        return Err(refused());
    }
    let unit = offer
        .units
        .get(usize::from(unit_index))
        .ok_or_else(refused)?;
    let number = version(&unit.product_version).ok_or_else(refused)?;
    let artifact: Vec<u8> = sqlx::query_scalar(
        "SELECT a.canonical_bytes
        FROM product_versions p JOIN policy_artifacts a ON
            (p.artifact_id, p.artifact_revision, p.artifact_digest) =
            (a.artifact_id, a.artifact_revision, a.digest)
        WHERE p.product_id = $1 AND p.product_version = $2::text::numeric",
    )
    .bind(&unit.product_id)
    .bind(number.to_string())
    .fetch_one(&mut *tx)
    .await?;
    let policy: StoreEffect = serde_json::from_slice(&artifact).map_err(|_| refused())?;
    if unit.unit_kind != policy.unit_kind
        || unit.grant_key != policy.grant_key
        || unit.grant_revision != policy.grant_revision
        || unit.quantity > policy.max_unit_quantity
    {
        return Err(refused());
    }
    let digest = Sha256::digest(canonical_catalog_fragment(unit)?).to_vec();
    sqlx::query(
        "INSERT INTO store_units
        (catalog_revision,offer_key,unit_index,unit_digest,product_id,product_version)
        VALUES ($1,$2,$3,$4,$5,$6::text::numeric)",
    )
    .bind(revision)
    .bind(offer_key)
    .bind(i32::from(unit_index))
    .bind(digest)
    .bind(&unit.product_id)
    .bind(number.to_string())
    .execute(tx)
    .await?;
    Ok(())
}

#[tokio::test]
async fn catalog_policy_binding_and_account_held_delivery_context() -> Result<()> {
    let Some(db) = Database::create().await? else {
        eprintln!("SKIPPED entitlement test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let account = db.account().await?;
    let product = "oteryn.fixture_delivery";
    let mut tx = db.pool.begin().await?;
    oteryn_db::mutation_budget(&mut tx).await?;
    let policy = canonical_catalog_fragment(&StoreEffect {
        unit_kind: "ITEM".into(),
        grant_key: "fixture_item".into(),
        grant_revision: "1".into(),
        max_unit_quantity: 2,
    })?;
    let artifact = Uuid::now_v7();
    let digest = Sha256::digest(&policy).to_vec();
    sqlx::query("INSERT INTO policy_artifacts VALUES ($1,1,$2,$3)")
        .bind(artifact)
        .bind(&digest)
        .bind(policy)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO product_versions
        (product_id,product_version,entitlement_type,profile,scope,allow_open_end,allow_hold,
         release_rejected,post_delivery,artifact_id,artifact_revision,artifact_digest)
         VALUES ($1,1,'item','C','account',false,false,false,'deny_future_use',$2,1,$3)",
    )
    .bind(product)
    .bind(artifact)
    .bind(digest)
    .execute(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO activation VALUES ($1,1)")
        .bind(product)
        .execute(&mut *tx)
        .await?;
    #[derive(serde::Serialize)]
    struct Import {
        contract_version: u8,
        offers: [crate::catalog::Offer; 1],
    }
    let offer = crate::catalog::Offer {
        offer_key: "fixture-item".into(),
        currency: "COINS".into(),
        unit_price: "2".into(),
        max_quantity: 1,
        purchasable: false,
        units: ["fixture_item", "unapproved_item"]
            .map(|key| crate::catalog::Unit {
                product_id: product.into(),
                product_version: "1".into(),
                unit_kind: "ITEM".into(),
                grant_key: key.into(),
                grant_revision: "1".into(),
                quantity: 2,
            })
            .to_vec(),
    };
    let bytes = serde_json::to_vec(&Import {
        contract_version: 1,
        offers: [offer],
    })
    .map_err(|_| refused())?;
    let catalog = crate::catalog::Catalog::parse(&bytes).map_err(|_| refused())?;
    crate::catalog::insert_revision(&mut tx, &catalog, account)
        .await
        .map_err(|_| refused())?;
    enroll_unit(&mut tx, catalog.revision(), "fixture-item", 0).await?;
    assert!(
        enroll_unit(&mut tx, catalog.revision(), "fixture-item", 1)
            .await
            .is_err()
    );
    tx.commit().await?;

    let right = issue(
        &db.pool,
        enabled(),
        account,
        &Grant {
            product,
            version: 1,
            target: Target::Account(account),
            source: Uuid::now_v7(),
            ordinal: 0,
            starts: None,
            seconds: 90,
        },
    )
    .await?;
    let op = Operation {
        right: right.entitlement_id,
        revision: right.revision,
        version: 1,
        delivery: Uuid::now_v7(),
        authority: Uuid::now_v7(),
        service: "fixture.item",
        service_version: 1,
        context: DeliveryContext {
            account,
            character: Uuid::now_v7(),
            world: Uuid::now_v7(),
            channel: Uuid::now_v7(),
        },
    };
    let mut tx = db.pool.begin().await?;
    oteryn_db::mutation_budget(&mut tx).await?;
    op.bind_intent(&mut tx).await?;
    op.bind_intent(&mut tx).await?;
    let altered = Operation {
        context: DeliveryContext {
            channel: Uuid::now_v7(),
            ..op.context
        },
        ..op
    };
    assert!(altered.bind_intent(&mut tx).await.is_err());
    tx.commit().await?;
    db.close().await
}

mod closure_tests {
    use super::*;
    use oteryn_identity::termination::{
        ActorProof, Boundary, BoundaryFuture, Config, Error, Termination, Terminations,
        WorkerResult,
    };
    use sqlx::{Postgres, Transaction};
    use std::sync::Arc;
    use tokio::sync::Notify;

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
    const PRODUCT: &str = "oteryn.fixture_service";
    const PASSWORD: &str = "fixture closure test password";

    #[derive(Debug, Default)]
    struct ClosureBoundary {
        request_gate: Option<(Notify, Notify)>,
    }

    impl Boundary for ClosureBoundary {
        fn authorize<'a>(
            &'a self,
            _: &'a mut Transaction<'_, Postgres>,
            account: Uuid,
            proof: &'a ActorProof,
        ) -> BoundaryFuture<'a> {
            Box::pin(async move {
                if proof.0 != account.to_string() {
                    return Err(Error::Unauthorized);
                }
                Ok(())
            })
        }

        fn check_blockers<'a>(
            &'a self,
            _: &'a mut Transaction<'_, Postgres>,
            _: Uuid,
        ) -> BoundaryFuture<'a> {
            Box::pin(async { Ok(()) })
        }

        fn requested<'a>(
            &'a self,
            _: &'a mut Transaction<'_, Postgres>,
            _: &'a Termination,
        ) -> BoundaryFuture<'a> {
            Box::pin(async {
                if let Some((entered, release)) = &self.request_gate {
                    entered.notify_one();
                    release.notified().await;
                }
                Ok(())
            })
        }

        fn revoke<'a>(
            &'a self,
            _: &'a mut Transaction<'_, Postgres>,
            _: Uuid,
            _: bool,
        ) -> BoundaryFuture<'a> {
            Box::pin(async { Ok(()) })
        }
    }

    struct Scenario {
        db: Database,
        ledger_pool: PgPool,
        service: Terminations,
        grant: Grant<'static>,
        original: ResultingRight,
        delivery: Operation,
    }

    impl Scenario {
        async fn new(boundary: Arc<ClosureBoundary>) -> TestResult<Self> {
            let db = Database::create_for(true)
                .await?
                .ok_or("PORTAL_TEST_DATABASE_URL required for entitlement closure tests")?;
            // The full Platform schema has its own events table. Fixture ledger
            // writes resolve the ledger first, while Identity uses its normal path.
            let ledger_pool = Database::connect(
                &std::env::var("PORTAL_TEST_DATABASE_URL")?,
                format!("{}, {}", db.ledger, db.platform),
            )
            .await?;
            let account = db.account().await?;
            sqlx::query("UPDATE accounts SET password_hash = $2 WHERE id = $1")
                .bind(account)
                .bind(oteryn_identity::password::hash(PASSWORD)?)
                .execute(&db.pool)
                .await?;
            db.register(PRODUCT, 1, "D", "account").await?;
            let grant = Grant {
                product: PRODUCT,
                version: 1,
                target: Target::Account(account),
                source: Uuid::now_v7(),
                ordinal: 0,
                starts: None,
                seconds: 3600,
            };
            let original = issue(&ledger_pool, enabled(), account, &grant).await?;
            let delivery = Operation {
                right: original.entitlement_id,
                revision: 2,
                version: 1,
                delivery: Uuid::now_v7(),
                authority: Uuid::now_v7(),
                context: DeliveryContext {
                    account,
                    character: Uuid::now_v7(),
                    world: Uuid::now_v7(),
                    channel: Uuid::now_v7(),
                },
                service: "fixture.rename",
                service_version: 1,
            };
            let service = Terminations::new(
                db.pool.clone(),
                Config {
                    enabled: true,
                    ..Config::default()
                },
                boundary,
            )?;
            Ok(Self {
                db,
                ledger_pool,
                service,
                grant,
                original,
                delivery,
            })
        }

        async fn close(self) -> Result<()> {
            self.ledger_pool.close().await;
            self.db.close().await
        }

        fn account(&self) -> Uuid {
            self.delivery.context.account
        }

        async fn request(&self) -> TestResult<Termination> {
            Ok(self
                .service
                .request(
                    self.account(),
                    &ActorProof(self.account().to_string()),
                    PASSWORD,
                    "TERMINATE",
                )
                .await?)
        }

        async fn cancel(&self) -> TestResult {
            self.service
                .cancel(
                    self.account(),
                    &ActorProof(self.account().to_string()),
                    PASSWORD,
                )
                .await?;
            Ok(())
        }

        async fn issue_new(&self) -> Result<ResultingRight> {
            let grant = Grant {
                source: Uuid::now_v7(),
                ..self.grant
            };
            issue(&self.ledger_pool, enabled(), self.account(), &grant).await
        }

        async fn reserve(&self, reservation: Uuid) -> Result<()> {
            reserve(&self.ledger_pool, enabled(), &self.delivery, reservation).await
        }
    }

    #[tokio::test]
    async fn request_fences_new_issuance_and_reservation() -> TestResult {
        let scope = Scenario::new(Arc::default()).await?;
        scope.request().await?;
        assert!(matches!(
            scope.issue_new().await,
            Err(sqlx::Error::Protocol(_))
        ));
        assert!(matches!(
            scope.reserve(Uuid::now_v7()).await,
            Err(sqlx::Error::Protocol(_))
        ));
        assert_eq!(
            issue(&scope.ledger_pool, enabled(), scope.account(), &scope.grant).await?,
            scope.original,
        );
        scope.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_reopens_only_after_fresh_eligibility() -> TestResult {
        let scope = Scenario::new(Arc::default()).await?;
        scope.request().await?;
        let reservation = Uuid::now_v7();
        assert!(matches!(
            scope.reserve(reservation).await,
            Err(sqlx::Error::Protocol(_))
        ));

        sqlx::query("UPDATE accounts SET status = 'suspended' WHERE id = $1")
            .bind(scope.account())
            .execute(&scope.db.pool)
            .await?;
        scope.cancel().await?;
        assert!(matches!(
            scope.issue_new().await,
            Err(sqlx::Error::Protocol(_))
        ));
        assert!(matches!(
            scope.reserve(reservation).await,
            Err(sqlx::Error::Protocol(_))
        ));

        sqlx::query("UPDATE accounts SET status = 'active' WHERE id = $1")
            .bind(scope.account())
            .execute(&scope.db.pool)
            .await?;
        scope.issue_new().await?;
        scope.reserve(reservation).await?;
        assert_eq!(
            issue(&scope.ledger_pool, enabled(), scope.account(), &scope.grant).await?,
            scope.original,
        );
        scope.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn finalization_refuses_without_entitlement_disposition_proof() -> TestResult {
        let scope = Scenario::new(Arc::default()).await?;
        let closure = scope.request().await?;
        sqlx::query(
            "UPDATE account_terminations
            SET created_at = now() - interval '15 days', scheduled_for = now() - interval '1 day'
            WHERE id = $1",
        )
        .bind(closure.id)
        .execute(&scope.db.pool)
        .await?;
        assert_eq!(
            scope.service.run_worker(1).await?,
            WorkerResult {
                finalized: 0,
                blocked: 1
            }
        );
        assert!(scope.service.has_pending(scope.account()).await?);
        let status = scope
            .service
            .latest_status(scope.account())
            .await?
            .ok_or("missing pending closure status")?;
        assert_eq!(
            status.game,
            oteryn_identity::termination::status::GameState::Unavailable
        );
        assert!(!status.close_issued);
        let status: String = sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
            .bind(scope.account())
            .fetch_one(&scope.db.pool)
            .await?;
        assert_eq!(status, "active");
        assert!(matches!(
            scope.issue_new().await,
            Err(sqlx::Error::Protocol(_))
        ));
        scope.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn repeat_request_preserves_one_fence_and_original_deadline() -> TestResult {
        let scope = Scenario::new(Arc::default()).await?;
        let first = scope.request().await?;
        let repeat = scope.request().await?;
        assert_eq!(first.id, repeat.id);
        assert_eq!(first.scheduled_for, repeat.scheduled_for);
        let requests: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM account_termination_events
            WHERE termination_id = $1 AND kind = 'requested'",
        )
        .bind(first.id)
        .fetch_one(&scope.db.pool)
        .await?;
        assert_eq!(requests, 1);
        assert!(matches!(
            scope.issue_new().await,
            Err(sqlx::Error::Protocol(_))
        ));
        scope.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn in_flight_closure_holds_the_ledger_admission_lock() -> TestResult {
        let boundary = Arc::new(ClosureBoundary {
            request_gate: Some(Default::default()),
        });
        let scope = Scenario::new(boundary.clone()).await?;
        let (entered, release) = boundary.request_gate.as_ref().ok_or("missing lock probe")?;
        {
            let request = scope.request();
            tokio::pin!(request);
            tokio::select! {
                result = &mut request => return Err(format!("request finished before lock probe: {result:?}").into()),
                () = entered.notified() => {}
            }
            // This is the lock used by issuance and reservation. Probe with NOWAIT
            // so the assertion does not depend on a sleep or a raised lock timeout.
            let blocked = sqlx::query("SELECT FROM accounts WHERE id = $1 FOR SHARE NOWAIT")
                .bind(scope.account())
                .execute(&scope.db.pool)
                .await;
            release.notify_one();
            request.await?;
            assert!(matches!(blocked, Err(sqlx::Error::Database(error))
                if error.code().as_deref() == Some("55P03")));
        }
        assert!(matches!(
            scope.issue_new().await,
            Err(sqlx::Error::Protocol(_))
        ));
        assert!(matches!(
            scope.reserve(Uuid::now_v7()).await,
            Err(sqlx::Error::Protocol(_))
        ));
        scope.close().await?;
        Ok(())
    }
}

#[tokio::test]
async fn entitlement_issuance_through_scoped_postgres_function()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    use crate::entitlement_issuance::{
        AdminAccountGrant, IssuanceError, issue_admin_account_grant,
    };

    let url = std::env::var("PORTAL_TEST_DATABASE_URL")
        .map_err(|_| "PORTAL_TEST_DATABASE_URL is required for ENT-6 issuance tests")?;
    let db = Database::create().await?.ok_or("missing ENT-6 database")?;
    let mut issuer = None;
    let result = async {
        let account = db.account().await?;
        let other = db.account().await?;
        let product = "oteryn.ent6_badge";
        db.register(product, u64::MAX, "A", "account").await?;
        sqlx::raw_sql(include_str!(
            "../../../migrations/20261209120000_ent_6_entitlement_issuance_functions.sql"
        ))
        .execute(&db.pool)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "GRANT USAGE ON SCHEMA {} TO oteryn_entitlement_issuer",
            db.platform
        )))
        .execute(&db.pool)
        .await?;
        let search_path = db.platform.clone();
        let scoped = sqlx::postgres::PgPoolOptions::new()
            .after_connect(move |connection, _| {
                let search_path = search_path.clone();
                Box::pin(async move {
                    sqlx::query("SET ROLE oteryn_entitlement_issuer")
                        .execute(&mut *connection)
                        .await?;
                    sqlx::query("SELECT set_config('search_path', $1, false)")
                        .bind(search_path)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        let scoped = issuer.insert(scoped);
        let grant = AdminAccountGrant {
            operation_id: Uuid::now_v7(),
            source_record_id: Uuid::now_v7(),
            source_unit: u32::MAX,
            account_id: account,
            product_id: product,
            product_version: u64::MAX,
            duration_seconds: 60,
            starts_at_epoch_second: None,
        };
        assert!(matches!(
            issue_admin_account_grant(scoped, EntitlementLedgerFlags::default(), grant).await,
            Err(IssuanceError::Disabled)
        ));
        let before: i64 = sqlx::query_scalar("SELECT count(*) FROM rights")
            .fetch_one(&db.pool)
            .await?;
        assert_eq!(before, 0);

        let (first, retry) = tokio::join!(
            issue_admin_account_grant(scoped, enabled(), grant),
            issue_admin_account_grant(scoped, enabled(), grant),
        );
        let first = first?;
        assert_eq!(retry?, first);
        assert_eq!(first.revision, 1);
        assert_eq!(
            (first.effective_until - first.effective_from).whole_seconds(),
            60
        );
        let (artifact, digest): (Uuid, Vec<u8>) =
            sqlx::query_as("SELECT artifact_id, artifact_digest FROM product_versions")
                .fetch_one(&db.pool)
                .await?;
        let expected = Grant {
            product,
            version: grant.product_version,
            target: Target::Account(account),
            source: grant.source_record_id,
            ordinal: grant.source_unit,
            starts: None,
            seconds: 60,
        }
        .canonical((artifact, 1, &digest))?;
        let (id, bytes): (Uuid, Vec<u8>) = sqlx::query_as(
            "SELECT entitlement_id, request_bytes FROM events WHERE operation_id = $1",
        )
        .bind(grant.operation_id)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!((id, bytes), (first.entitlement_id, expected));

        for (bad, code) in [
            (
                AdminAccountGrant {
                    duration_seconds: 0,
                    ..grant
                },
                "22023",
            ),
            (
                AdminAccountGrant {
                    product_version: 0,
                    ..grant
                },
                "22023",
            ),
            (
                AdminAccountGrant {
                    operation_id: Uuid::now_v7(),
                    source_record_id: Uuid::now_v7(),
                    starts_at_epoch_second: Some(i64::MAX),
                    ..grant
                },
                "22023",
            ),
            (
                AdminAccountGrant {
                    duration_seconds: 61,
                    ..grant
                },
                "23505",
            ),
            (
                AdminAccountGrant {
                    account_id: other,
                    ..grant
                },
                "23505",
            ),
            (
                AdminAccountGrant {
                    operation_id: Uuid::now_v7(),
                    ..grant
                },
                "23505",
            ),
        ] {
            let error = issue_admin_account_grant(scoped, enabled(), bad)
                .await
                .err()
                .ok_or("invalid or conflicting issuance succeeded")?;
            assert!(matches!(error, IssuanceError::Database(error)
                if error.as_database_error().and_then(|e| e.code()).as_deref() == Some(code)));
        }

        let fresh = AdminAccountGrant {
            operation_id: Uuid::now_v7(),
            source_record_id: Uuid::now_v7(),
            ..grant
        };
        sqlx::query(
            "INSERT INTO account_terminations (account_id, scheduled_for)
             VALUES ($1, now() + interval '2 days')",
        )
        .bind(account)
        .execute(&db.pool)
        .await?;
        let denied = issue_admin_account_grant(scoped, enabled(), fresh).await;
        assert!(matches!(denied, Err(IssuanceError::Database(error))
            if error.as_database_error().and_then(|e| e.code()).as_deref() == Some("23514")));
        sqlx::query("UPDATE account_terminations SET cancelled_at = now() WHERE account_id = $1")
            .bind(account)
            .execute(&db.pool)
            .await?;

        sqlx::query("DELETE FROM activation")
            .execute(&db.pool)
            .await?;
        let replay = issue_admin_account_grant(scoped, enabled(), grant).await?;
        assert_eq!(replay, first);
        let denied = issue_admin_account_grant(scoped, enabled(), fresh).await;
        assert!(matches!(denied, Err(IssuanceError::Database(error))
            if error.as_database_error().and_then(|e| e.code()).as_deref() == Some("23514")));
        let counts: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM rights), (SELECT count(*) FROM events),
                    (SELECT count(*) FROM source_events)",
        )
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(counts, (1, 1, 1));
        Ok::<(), Box<dyn std::error::Error>>(())
    }
    .await;
    if let Some(pool) = issuer {
        pool.close().await;
    }
    db.close().await?;
    result
}
