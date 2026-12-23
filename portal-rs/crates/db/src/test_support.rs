//! Test-only isolation for schemas sharing database-wide advisory lock keys.
//!
//! Acquire once at the outer test entry, before creating fixtures. Keep the guard
//! through fixture cleanup. Concurrent actors *within* a test remain concurrent.

use std::time::Duration;

use sqlx::{Connection, PgConnection, PgPool};
use tokio::sync::{Mutex, MutexGuard};

static GLOBAL_LOCK_TEST: Mutex<()> = Mutex::const_new(());

/// Reproduce the claim transition in upgrade fixtures predating mail claim accounting.
pub async fn claim_pre_mail_accounting(
    pool: &PgPool,
    batch: i64,
    lease_seconds: i32,
) -> Result<Vec<crate::outbox::Job>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "WITH exhausted AS (
            SELECT id FROM outbox WHERE state='running' AND leased_until<=now()
              AND attempts>=max_attempts ORDER BY leased_until FOR UPDATE SKIP LOCKED LIMIT $1
         )
         UPDATE outbox o SET state='dead', leased_until=NULL,
            last_error='lease expired on final attempt', updated_at=now()
         FROM exhausted WHERE o.id=exhausted.id",
    )
    .bind(batch)
    .execute(&mut *tx)
    .await?;
    let rows: Vec<(sqlx::types::Uuid, String, String, i32)> = sqlx::query_as(
        "WITH due AS (
            SELECT id FROM outbox
            WHERE (state='pending' AND run_after<=now())
               OR (state='running' AND leased_until<=now() AND attempts<max_attempts)
            ORDER BY run_after,id FOR UPDATE SKIP LOCKED LIMIT $1
         )
         UPDATE outbox o SET state='running', attempts=attempts+1,
            leased_until=now()+make_interval(secs => $2), updated_at=now()
         FROM due WHERE o.id=due.id RETURNING o.id,o.kind,o.payload::text,o.attempts",
    )
    .bind(batch)
    .bind(f64::from(lease_seconds))
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(rows
        .into_iter()
        .map(|(id, kind, payload, attempts)| crate::outbox::Job {
            id,
            kind,
            payload,
            attempts,
        })
        .collect())
}

/// Wait for headroom before exercising a live PostgreSQL fixed-window budget.
pub async fn wait_for_rate_window(
    pool: &PgPool,
    window_seconds: i64,
    headroom_seconds: u32,
) -> Result<(), sqlx::Error> {
    // A valid window needs at most the requested headroom plus one poll.
    let timeout = Duration::from_secs(u64::from(headroom_seconds) + 2);
    tokio::time::timeout(timeout, async {
        loop {
            let remaining: f64 = sqlx::query_scalar(
                "SELECT ($1::bigint - mod(extract(epoch FROM pg_catalog.clock_timestamp()), $1::bigint))::double precision",
            )
            .bind(window_seconds)
            .fetch_one(pool)
            .await?;
            if remaining > f64::from(headroom_seconds) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_secs_f64(remaining)).await;
        }
    })
    .await
    .map_err(|_| sqlx::Error::Protocol("timed out waiting for rate-limit window headroom".into()))?
}

/// Create a dedicated schema for a PostgreSQL test.
pub async fn create_fixture_schema(pool: &PgPool, name: &str) -> Result<(), sqlx::Error> {
    fixture_schema_ddl(
        pool,
        name,
        "SELECT pg_catalog.format('CREATE SCHEMA %I', $1::text)",
    )
    .await
}

/// Remove an isolated test schema and its ENT-1 ledger after the test pool has closed.
pub async fn drop_fixture_schema<'a>(
    executor: impl sqlx::Acquire<'a, Database = sqlx::Postgres>,
    name: &str,
) -> Result<(), sqlx::Error> {
    let mut connection = executor.acquire().await?;
    // Match ENT-1's namespace for isolated Platform schemas. A fixture that
    // applies only older migrations may have no ledger schema.
    let sql: String = sqlx::query_scalar(
        "SELECT pg_catalog.format(
            'DROP SCHEMA IF EXISTS %I CASCADE; DROP SCHEMA %I CASCADE',
            'entitlement_' || pg_catalog.md5(schema_name), schema_name
         )
         FROM (SELECT $1::text::pg_catalog.name::text AS schema_name) AS fixture",
    )
    .bind(name)
    .fetch_one(&mut *connection)
    .await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(&mut *connection)
        .await?;
    Ok(())
}

async fn fixture_schema_ddl(
    pool: &PgPool,
    name: &str,
    statement: &'static str,
) -> Result<(), sqlx::Error> {
    let sql: String = sqlx::query_scalar(statement)
        .bind(name)
        .fetch_one(pool)
        .await?;
    sqlx::query(sqlx::AssertSqlSafe(sql)).execute(pool).await?;
    Ok(())
}

/// Create a live browser session for an authority-lock test.
pub async fn authority_session_fixture(
    pool: &PgPool,
    account: sqlx::types::Uuid,
) -> Result<Vec<u8>, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO web_sessions (id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at)
         VALUES (sha256(uuid_send(uuidv7())),$1,repeat('a',64),'authority test',
                 now()+interval '1 hour',now()+interval '1 day') RETURNING id_hash",
    )
    .bind(account)
    .fetch_one(pool)
    .await
}

/// Let an authority writer reach the ingress fence while a reader owns it.
pub async fn contend_authority_writer<T>(
    pool: &PgPool,
    session_hash: &[u8],
    writer: impl std::future::Future<Output = T>,
) -> Result<T, sqlx::Error> {
    let mut reader = pool.begin().await?;
    sqlx::query(
        "SELECT pg_advisory_xact_lock_shared(hashtextextended('admin-control-ownership',0))",
    )
    .execute(&mut *reader)
    .await?;
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended('admin-control-http',0))")
        .execute(&mut *reader)
        .await?;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *reader)
        .await?;
    let mut writer = std::pin::pin!(writer);
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            tokio::select! {
                _ = &mut writer => {
                    return Err(sqlx::Error::Protocol("writer completed while ingress was held".into()));
                }
                _ = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
            // PostgreSQL otherwise caches pg_stat_activity for this transaction.
            sqlx::query("SELECT pg_stat_clear_snapshot()")
                .execute(&mut *reader)
                .await?;
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                    SELECT FROM pg_stat_activity
                    WHERE $1=ANY(pg_blocking_pids(pid)) AND wait_event='advisory'
                      AND query=$2
                 )",
            )
            .bind(pid)
            .bind("SELECT pg_advisory_xact_lock(hashtextextended('admin-control-http',0))")
            .fetch_one(&mut *reader)
            .await?;
            if waiting {
                return Ok(());
            }
        }
    })
    .await
    .map_err(|_| sqlx::Error::Protocol("writer did not wait for ingress".into()))??;
    sqlx::query(
        "SELECT a.id FROM accounts a JOIN web_sessions s ON s.account_id=a.id
                 WHERE s.id_hash=$1 FOR UPDATE OF a NOWAIT",
    )
    .bind(session_hash)
    .fetch_optional(&mut *reader)
    .await?;
    sqlx::query("SELECT id_hash FROM web_sessions WHERE id_hash=$1 FOR UPDATE NOWAIT")
        .bind(session_hash)
        .fetch_one(&mut *reader)
        .await?;
    reader.commit().await?;
    Ok(writer.await)
}

/// Retains test ownership independently of fixture pools and mutation budgets.
#[derive(Debug)]
pub struct GlobalLockGuard {
    // Closing this dedicated session releases the test-only advisory lock, even
    // when a test unwinds. Never return a locked session to a connection pool.
    _connection: PgConnection,
    _local: MutexGuard<'static, ()>,
}

/// Serialize PostgreSQL tests using the global lock hierarchy on one database.
///
/// The local mutex bounds waiting connections to one per test binary; the session
/// lock also coordinates different crates/binaries. This key is test-only and
/// distinct from production gates (64002, 71010, and 22005160000). Waiting here
/// happens before the unchanged three-second mutation acquisition budget begins.
///
/// Returns `Ok(None)` when no test database is configured.
pub async fn global_lock_guard() -> Result<Option<GlobalLockGuard>, sqlx::Error> {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        return Ok(None);
    };
    let local = GLOBAL_LOCK_TEST.lock().await;
    let mut connection = PgConnection::connect(&url).await?;
    // A blocking SELECT can hold a snapshot needed to finish a concurrent index build.
    let mut retry = tokio::time::interval(Duration::from_millis(25));
    loop {
        retry.tick().await;
        if sqlx::query_scalar("SELECT pg_try_advisory_lock(684326110016002)")
            .fetch_one(&mut connection)
            .await?
        {
            break;
        }
    }
    Ok(Some(GlobalLockGuard {
        _connection: connection,
        _local: local,
    }))
}

/// Unix time with at least 15 seconds left in its 30-second TOTP step.
///
/// A fixture that confirms with the previous step's code needs that margin: the
/// code is refused once the next step starts.
pub async fn unix_seconds_early_in_totp_step() -> u64 {
    loop {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if now % 30 < 15 {
            return now;
        }
        tokio::time::sleep(Duration::from_secs(30 - now % 30)).await;
    }
}

/// Persist a chargeback hold and its unresolved reversal for an existing payer.
pub async fn coin_chargeback_hold(
    pool: &sqlx::PgPool,
    account: sqlx::types::Uuid,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let order: sqlx::types::Uuid = sqlx::query_scalar("WITH quote AS (
        INSERT INTO coin_purchase_quotes(id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at,consumed_at)
        VALUES(uuidv7(),$1,uuidv7(),10,100,'EUR',2,'testing',now(),now())
        RETURNING id,package_id
    ) INSERT INTO coin_purchase_orders(id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,currency,exponent,environment,payment_intent_id,state,code,review_required)
      SELECT uuidv7(),$1,uuidv7(),id,package_id,10,100,'EUR',2,'testing',uuidv7(),'processing','review',true FROM quote RETURNING id")
        .bind(account).fetch_one(&mut *tx).await?;
    sqlx::query("INSERT INTO coin_purchase_reversals(id,order_id,payer_account_id,kind,provider,provider_event_id,coins,debited,outcome)
                 VALUES(uuidv7(),$1,$2,'chargeback','test',$1::text,10,0,'held')")
        .bind(order).bind(account).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO coin_purchase_holds(account_id,order_id,reason) VALUES ($1,$2,'reversal_insufficient_balance')")
        .bind(account).bind(order).execute(&mut *tx).await?;
    tx.commit().await
}

/// English and Polish bodies plus explicit approval for a fixture document.
pub const APPROVED_SIGNUP_EDITION: (&str, &str, bool) = (
    "Accepted English fixture edition.",
    "Zatwierdzony dokument testowy.",
    true,
);

/// Seed published bilingual, approved legal editions in an isolated registration fixture.
pub async fn seed_final_signup_editions(
    pool: &sqlx::PgPool,
    version: &str,
) -> Result<(), sqlx::Error> {
    seed_signup_editions(
        pool,
        version,
        APPROVED_SIGNUP_EDITION,
        APPROVED_SIGNUP_EDITION,
    )
    .await
}

/// Seed matching published rows and immutable snapshots. Each document can be
/// backed by a legacy snapshot that lacks explicit approval.
pub async fn seed_signup_editions(
    pool: &sqlx::PgPool,
    version: &str,
    terms: (&str, &str, bool),
    privacy: (&str, &str, bool),
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "WITH texts(slug,english,polish,approved) AS (
             VALUES ('terms-of-service',$2::text,$3::text,$4::boolean),
                    ('privacy-policy',$5::text,$6::text,$7::boolean)
         ), documents AS (
             INSERT INTO pages(id,slug)
             SELECT uuidv7(),slug FROM texts RETURNING id,slug
         ), sources AS (
             INSERT INTO editorial_pages
                 (page_id,locale,title,body,published_at,legal_version,legal_effective_date)
             SELECT id,'en',slug,english,now(),$1,'2026-11-22'
             FROM documents JOIN texts USING (slug) RETURNING *
         ), translations AS (
             INSERT INTO editorial_pages
                 (page_id,locale,title,body,published_at,legal_version,legal_effective_date,source_revision)
             SELECT page_id,'pl',title,polish,now(),legal_version,
                    legal_effective_date,revision
             FROM sources JOIN texts ON texts.slug=sources.title RETURNING *
         )
         INSERT INTO page_legal_versions(page_id,locale,version,content)
         SELECT page_id,locale,legal_version,jsonb_build_object(
             'title',title,'body',body,'effective',legal_effective_date::text)
             || CASE WHEN approved THEN '{\"final_approved\":true}'::jsonb ELSE '{}'::jsonb END
         FROM (SELECT * FROM sources UNION ALL SELECT * FROM translations) editions
         JOIN texts ON texts.slug=editions.title",
    )
    .bind(version)
    .bind(terms.0)
    .bind(terms.1)
    .bind(terms.2)
    .bind(privacy.0)
    .bind(privacy.1)
    .bind(privacy.2)
    .execute(pool)
    .await?;
    Ok(())
}

/// Which connections [`lose_connections`] closes.
#[derive(Clone, Copy, Debug)]
pub enum ConnectionLoss {
    /// The one that runs the statement.
    Own,
    /// The one that runs the statement, inside its COMMIT, which then has no
    /// effect. The trigger must be `AFTER` and `DEFERRABLE INITIALLY DEFERRED`.
    Commit,
    /// The ones that wait in the pool.
    Waiting,
}

/// A pool on the fixture's schema that, like the deployed one, reuses a recent
/// connection without a test. Its application name is the schema, so
/// [`lose_connections`] closes no other connection.
pub async fn untested_pool(fixture: &PgPool) -> Result<PgPool, sqlx::Error> {
    let schema: String = sqlx::query_scalar("SELECT current_schema()::text")
        .fetch_one(fixture)
        .await?;
    let options = (*fixture.connect_options())
        .clone()
        .application_name(&schema)
        .options([("search_path", format!("{schema},pg_catalog"))]);
    Ok(crate::pool_options(4, Duration::from_secs(3600)).connect_lazy_with(options))
}

/// Close connections of an [`untested_pool`] once, at the `nth` firing of `trigger`
/// (timing, table and condition). Call it right before the request under test.
pub async fn lose_connections(
    pool: &PgPool,
    loss: ConnectionLoss,
    nth: i64,
    trigger: &str,
) -> Result<(), sqlx::Error> {
    let constraint = match loss {
        ConnectionLoss::Commit => "CONSTRAINT ",
        ConnectionLoss::Own | ConnectionLoss::Waiting => "",
    };
    let close = match loss {
        ConnectionLoss::Own | ConnectionLoss::Commit => "pg_terminate_backend(pg_backend_pid())",
        ConnectionLoss::Waiting => {
            "pg_terminate_backend(pid,5000) FROM pg_stat_activity
             WHERE application_name=current_schema() AND pid<>pg_backend_pid()"
        }
    };
    // A sequence keeps its value when the closed connection rolls back.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP FUNCTION IF EXISTS lose_connections() CASCADE;
         DROP SEQUENCE IF EXISTS connection_losses;
         CREATE SEQUENCE connection_losses;
         CREATE FUNCTION lose_connections() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF nextval('connection_losses')={nth} THEN PERFORM {close}; END IF;
             RETURN NEW;
         END $$;
         CREATE {constraint}TRIGGER lose_connections {trigger} EXECUTE FUNCTION lose_connections()"
    )))
    .execute(&mut *crate::tested_connection(pool).await?)
    .await?;
    let size = pool.options().get_max_connections();
    let mut waiting = Vec::new();
    for _ in 0..size {
        waiting.push(pool.acquire().await?);
    }
    drop(waiting);
    tokio::time::timeout(Duration::from_secs(10), async {
        while pool.num_idle() != size as usize {
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| sqlx::Error::PoolTimedOut)
}

/// Whether the `nth` firing that closes the connections was reached.
pub async fn connections_lost(pool: &PgPool, nth: i64) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT is_called AND last_value>=$1 FROM connection_losses")
        .bind(nth)
        .fetch_one(&mut *crate::tested_connection(pool).await?)
        .await
}
