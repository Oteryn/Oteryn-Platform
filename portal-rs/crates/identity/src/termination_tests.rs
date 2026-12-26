use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
pub(super) struct Database {
    pub(super) pool: PgPool,
    admin: PgPool,
    schema: String,
    // Declared last so it is released after the schema is dropped.
    _guard: Option<oteryn_db::test_support::GlobalLockGuard>,
}
impl Database {
    pub(super) async fn new() -> TestResult<Option<Self>> {
        Self::new_at(None).await
    }
    pub(super) async fn new_at(target: Option<i64>) -> TestResult<Option<Self>> {
        let Some(db) = Self::open().await? else {
            return Ok(None);
        };
        if let Some(target) = target {
            oteryn_db::MIGRATOR.run_to(target, &db.pool).await?;
        } else {
            oteryn_db::migrate(&db.pool).await?;
        }
        Ok(Some(db))
    }
    async fn open() -> TestResult<Option<Self>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED termination PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        // Finalization takes the database-wide RBAC fence (advisory 71010) and
        // the admin-control advisory locks under the sweep's 50 ms lock budget.
        // Schemas do not isolate advisory locks, so a sweep contested by
        // another test yields as blocked before it issues its close intent.
        let guard = oteryn_db::test_support::global_lock_guard().await?;
        let admin = oteryn_db::lazy_pool(&url)?;
        let schema = format!("termination_test_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let pool = Self::connect(&url, &schema).await?;
        Ok(Some(Self {
            pool,
            admin,
            schema,
            _guard: guard,
        }))
    }
    async fn connect(url: &str, schema: &str) -> sqlx::Result<PgPool> {
        let path = schema.to_owned();
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(5)
            .after_connect(move |conn, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(path)
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(url)
            .await
    }
    pub(super) async fn account(&self) -> TestResult<AccountId> {
        let hash = password::hash("termination test password")?;
        Ok(sqlx::query_scalar("INSERT INTO accounts (email,password_hash,status,locale,email_verified_at,public_account_association,public_status_visible) VALUES ($1,$2,'active','en',now(),true,true) RETURNING id")
            .bind(format!("{}@example.test",Uuid::now_v7())).bind(hash).fetch_one(&self.pool).await?)
    }
    pub(super) async fn due(&self, id: Uuid) -> TestResult {
        sqlx::query("UPDATE account_terminations SET created_at=now()-interval '15 days',scheduled_for=now()-interval '1 day' WHERE id=$1").bind(id).execute(&self.pool).await?;
        Ok(())
    }
    pub(super) async fn close(self) -> TestResult {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
        self.admin.close().await;
        Ok(())
    }
}
/// Dependency adapter fixture that proves actor binding and transactional rollback.
#[derive(Debug, Default)]
struct BoundaryFixture {
    authorized: AtomicBool,
    blocked: AtomicBool,
    fail_revoke: AtomicBool,
    fail_reconcile: bool,
    finalization_gate: Option<(tokio::sync::Notify, tokio::sync::Notify)>,
}
impl Boundary for BoundaryFixture {
    fn reconcile<'a>(&'a self, _: &'a PgPool, _: i64) -> BoundaryFuture<'a> {
        Box::pin(async move {
            if self.fail_reconcile {
                Err(Error::UnknownState)
            } else {
                Ok(())
            }
        })
    }

    fn authorize<'a>(
        &'a self,
        _: &'a mut Transaction<'_, Postgres>,
        account: AccountId,
        proof: &'a ActorProof,
    ) -> BoundaryFuture<'a> {
        Box::pin(async move {
            self.authorized.store(true, Ordering::SeqCst);
            if proof.0 == account.to_string() {
                Ok(())
            } else {
                Err(Error::Unauthorized)
            }
        })
    }
    fn check_blockers<'a>(
        &'a self,
        _: &'a mut Transaction<'_, Postgres>,
        _: AccountId,
    ) -> BoundaryFuture<'a> {
        Box::pin(async move {
            if self.blocked.load(Ordering::SeqCst) {
                Err(Error::UnknownState)
            } else {
                Ok(())
            }
        })
    }
    fn revoke<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        account: AccountId,
        finalizing: bool,
    ) -> BoundaryFuture<'a> {
        Box::pin(async move {
            if finalizing && let Some((entered, release)) = &self.finalization_gate {
                entered.notify_one();
                release.notified().await;
            }
            sqlx::query("DELETE FROM web_sessions WHERE account_id=$1")
                .bind(account)
                .execute(&mut **tx)
                .await?;
            if self.fail_revoke.load(Ordering::SeqCst) {
                return Err(Error::UnknownState);
            }
            Ok(())
        })
    }
}
fn service(db: &Database, boundary: Arc<dyn Boundary>) -> Result<Terminations> {
    Terminations::new(
        db.pool.clone(),
        Config {
            enabled: true,
            ..Config::default()
        },
        boundary,
    )
}
async fn request(service: &Terminations, account: AccountId) -> Result<Termination> {
    service
        .request(
            account,
            &ActorProof(account.to_string()),
            "termination test password",
            "TERMINATE",
        )
        .await
}
async fn events(db: &Database) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM account_termination_events")
            .fetch_one(&db.pool)
            .await?,
    )
}
#[test]
fn configuration_defaults_and_bounds() {
    assert!(!Config::default().enabled);
    assert_eq!(Config::default().grace_days, 14);
    for days in [1, 14, 90] {
        assert!(
            Config {
                enabled: true,
                grace_days: days
            }
            .validate()
            .is_ok()
        );
    }
    for days in [-1, 0, 91, i32::MAX] {
        assert!(matches!(
            Config {
                enabled: true,
                grace_days: days
            }
            .validate(),
            Err(Error::InvalidInput)
        ));
    }
    assert!(!format!("{:?}", ActorProof("sensitive".into())).contains("sensitive"));
}
#[tokio::test]
async fn postgres_bad_password_never_reaches_sudo_authorization() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let account = db.account().await?;
    let boundary = Arc::new(BoundaryFixture::default());
    let service = service(&db, boundary.clone())?;
    let proof = ActorProof(account.to_string());
    let request = service.request(account, &proof, "wrong", "TERMINATE").await;
    let authorized_request = boundary.authorized.swap(false, Ordering::SeqCst);
    let cancellation = service.cancel(account, &proof, "wrong").await;
    db.close().await?;

    assert!(matches!(request, Err(Error::Unauthorized)));
    assert!(matches!(cancellation, Err(Error::Unauthorized)));
    assert!(
        !authorized_request,
        "request authorized sudo before password"
    );
    assert!(
        !boundary.authorized.load(Ordering::SeqCst),
        "cancellation authorized sudo before password"
    );
    Ok(())
}

#[tokio::test]
async fn postgres_request_cancel_reschedule_and_finalize() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let account = db.account().await?;
    let service = service(&db, Arc::new(BoundaryFixture::default()))?;
    let session = oteryn_db::test_support::authority_session_fixture(&db.pool, account).await?;
    let first = oteryn_db::test_support::contend_authority_writer(
        &db.pool,
        &session,
        request(&service, account),
    )
    .await??;
    let days:i64 = sqlx::query_scalar("SELECT extract(epoch FROM (scheduled_for-created_at))::bigint/86400 FROM account_terminations WHERE id=$1").bind(first.id).fetch_one(&db.pool).await?;
    assert_eq!(days, 14);
    assert_eq!(request(&service, account).await?.id, first.id);
    assert!(!service.finalize(account).await?);
    assert!(matches!(
        service
            .cancel(account, &ActorProof(account.to_string()), "wrong")
            .await,
        Err(Error::Unauthorized)
    ));
    assert!(matches!(
        service
            .cancel(account, &ActorProof(account.to_string()), "")
            .await,
        Err(Error::InvalidInput)
    ));
    assert!(matches!(
        service
            .cancel(
                account,
                &ActorProof(Uuid::now_v7().to_string()),
                "termination test password"
            )
            .await,
        Err(Error::Unauthorized)
    ));
    db.due(first.id).await?;
    service
        .cancel(
            account,
            &ActorProof(account.to_string()),
            "termination test password",
        )
        .await?;
    assert_eq!(service.run_worker(100).await?, WorkerResult::default());
    assert!(matches!(
        service
            .cancel(
                account,
                &ActorProof(account.to_string()),
                "termination test password"
            )
            .await,
        Err(Error::NoPending)
    ));
    let second = request(&service, account).await?;
    assert_ne!(first.id, second.id);
    db.due(second.id).await?;
    let session = oteryn_db::test_support::authority_session_fixture(&db.pool, account).await?;
    assert_eq!(
        oteryn_db::test_support::contend_authority_writer(
            &db.pool,
            &session,
            service.run_worker(100)
        )
        .await??
        .finalized,
        1
    );
    assert!(!service.finalize(account).await?);
    assert!(matches!(
        service
            .cancel(
                account,
                &ActorProof(account.to_string()),
                "termination test password"
            )
            .await,
        Err(Error::Unavailable)
    ));
    let closed = crate::accounts::Accounts {
        pool: db.pool.clone(),
    }
    .find_by_id(account)
    .await?
    .ok_or("missing account")?;
    assert_eq!(closed.status, "closed");
    assert_eq!(closed.email, format!("terminated+{account}"));
    assert!(!password::verify(
        "termination test password",
        &closed.password_hash
    ));
    assert!(closed.email_verified_at.is_none());
    assert!(!closed.public_account_association && !closed.public_status_visible);
    let generation: i64 =
        sqlx::query_scalar("SELECT native_security_generation FROM accounts WHERE id=$1")
            .bind(account)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(generation, 4);
    assert_eq!(events(&db).await?, 4);
    db.close().await
}
#[tokio::test]
async fn postgres_bad_input_and_actor_refusals() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let account = db.account().await?;
    let service = service(&db, Arc::new(BoundaryFixture::default()))?;
    let proof = ActorProof(account.to_string());
    for (pass, confirmation) in [
        ("", "TERMINATE"),
        ("termination test password", "terminate"),
    ] {
        assert!(matches!(
            service.request(account, &proof, pass, confirmation).await,
            Err(Error::InvalidInput)
        ));
    }
    assert!(matches!(
        service
            .request(account, &proof, &"x".repeat(1025), "TERMINATE")
            .await,
        Err(Error::InvalidInput)
    ));
    assert!(matches!(
        service.request(account, &proof, "wrong", "TERMINATE").await,
        Err(Error::Unauthorized)
    ));
    assert!(matches!(
        service
            .request(
                account,
                &ActorProof(Uuid::now_v7().to_string()),
                "termination test password",
                "TERMINATE"
            )
            .await,
        Err(Error::Unauthorized)
    ));
    assert!(matches!(
        request(&service, Uuid::now_v7()).await,
        Err(Error::Unavailable)
    ));
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(account)
        .execute(&db.pool)
        .await?;
    assert!(matches!(
        request(&service, account).await,
        Err(Error::Unavailable)
    ));
    assert!(matches!(
        service.run_worker(0).await,
        Err(Error::InvalidInput)
    ));
    assert_eq!(events(&db).await?, 0);
    db.close().await
}
#[tokio::test]
async fn postgres_unknown_dependencies_and_disabled_flag_deny() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let account = db.account().await?;
    let unavailable = service(&db, Arc::new(UnavailableBoundary))?;
    assert!(matches!(
        request(&unavailable, account).await,
        Err(Error::UnknownState)
    ));
    let disabled = Terminations::new(
        db.pool.clone(),
        Config::default(),
        Arc::new(BoundaryFixture::default()),
    )?;
    assert!(matches!(
        request(&disabled, account).await,
        Err(Error::Disabled)
    ));
    assert!(matches!(
        disabled
            .cancel(
                account,
                &ActorProof(account.to_string()),
                "termination test password"
            )
            .await,
        Err(Error::NoPending)
    ));
    let ready = service(&db, Arc::new(BoundaryFixture::default()))?;
    let termination = request(&ready, account).await?;
    db.due(termination.id).await?;
    assert_eq!(
        unavailable.run_worker(100).await?,
        WorkerResult {
            finalized: 0,
            blocked: 1
        }
    );
    assert_eq!(events(&db).await?, 1);
    assert_eq!(disabled.run_worker(100).await?.finalized, 1);
    assert_eq!(events(&db).await?, 2);
    db.close().await
}
#[tokio::test]
async fn postgres_blocker_rechecked_at_finalization() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let account = db.account().await?;
    let boundary = Arc::new(BoundaryFixture::default());
    let service = service(&db, boundary.clone())?;
    boundary.blocked.store(true, Ordering::SeqCst);
    assert!(matches!(
        service
            .request(
                account,
                &ActorProof(Uuid::now_v7().to_string()),
                "termination test password",
                "TERMINATE",
            )
            .await,
        Err(Error::Unauthorized)
    ));
    assert!(matches!(
        request(&service, account).await,
        Err(Error::UnknownState)
    ));
    boundary.blocked.store(false, Ordering::SeqCst);
    let termination = request(&service, account).await?;
    db.due(termination.id).await?;
    boundary.blocked.store(true, Ordering::SeqCst);
    assert_eq!(service.run_worker(100).await?.blocked, 1);
    assert_eq!(events(&db).await?, 1);
    boundary.blocked.store(false, Ordering::SeqCst);
    assert_eq!(service.run_worker(100).await?.finalized, 1);
    db.close().await
}
#[tokio::test]
async fn postgres_revocation_failure_rolls_back_lifecycle() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let account = db.account().await?;
    let boundary = Arc::new(BoundaryFixture::default());
    let service = service(&db, boundary.clone())?;
    sqlx::query("INSERT INTO web_sessions (id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token) VALUES ($1,$2,now()+interval '1 hour',now()+interval '1 day','test',$3)")
        .bind(vec![7u8;32]).bind(account).bind("a".repeat(64)).execute(&db.pool).await?;
    boundary.fail_revoke.store(true, Ordering::SeqCst);
    assert!(matches!(
        request(&service, account).await,
        Err(Error::UnknownState)
    ));
    let sessions: i64 = sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
        .bind(account)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(sessions, 1);
    assert_eq!(events(&db).await?, 0);
    boundary.fail_revoke.store(false, Ordering::SeqCst);
    let termination = request(&service, account).await?;
    db.due(termination.id).await?;
    boundary.fail_revoke.store(true, Ordering::SeqCst);
    assert_eq!(service.run_worker(100).await?.blocked, 1);
    let status: String = sqlx::query_scalar("SELECT status FROM accounts WHERE id=$1")
        .bind(account)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(status, "active");
    assert_eq!(events(&db).await?, 1);
    db.close().await
}
#[tokio::test]
async fn postgres_concurrent_requests_and_workers_are_idempotent() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let account = db.account().await?;
    let boundary = Arc::new(BoundaryFixture {
        finalization_gate: Some(Default::default()),
        ..BoundaryFixture::default()
    });
    let peer = service(&db, Arc::new(BoundaryFixture::default()))?;
    let service = service(&db, boundary.clone())?;
    let (first, second) = tokio::join!(request(&service, account), request(&service, account));
    let first = first?;
    assert_eq!(first.id, second?.id);
    db.due(first.id).await?;
    // Prove the peer can reach its decision while the first worker still
    // owns the account row, independent of scheduling or database speed.
    let (entered, release) = boundary.finalization_gate.as_ref().ok_or("missing gate")?;
    let first = service.finalize(account);
    tokio::pin!(first);
    tokio::select! {
        result = &mut first => return Err(format!("finalization ended before the gate: {result:?}").into()),
        () = entered.notified() => {}
    }
    let second = peer.finalize(account).await;
    release.notify_one();
    assert_eq!(u8::from(first.await?) + u8::from(second?), 1);
    assert_eq!(events(&db).await?, 2);
    db.close().await
}

#[tokio::test]
async fn postgres_closure_cutoff_is_sampled_after_the_role_fence() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let account = db.account().await?;
    let boundary = Arc::new(BoundaryFixture {
        finalization_gate: Some(Default::default()),
        ..BoundaryFixture::default()
    });
    let service = service(&db, boundary.clone())?;
    let termination = request(&service, account).await?;
    db.due(termination.id).await?;
    // Disposal attributes address-only invitations by this cutoff. Pause the
    // finalizer after it holds the role fence and sample the clock there.
    let (entered, release) = boundary.finalization_gate.as_ref().ok_or("missing gate")?;
    let finalize = service.finalize(account);
    tokio::pin!(finalize);
    tokio::select! {
        result = &mut finalize => return Err(format!("finalization ended before the gate: {result:?}").into()),
        () = entered.notified() => {}
    }
    let fenced: sqlx::types::time::OffsetDateTime =
        sqlx::query_scalar("SELECT clock_timestamp() FROM pg_sleep(0.01)")
            .fetch_one(&db.pool)
            .await?;
    release.notify_one();
    assert!(finalize.await?);
    let finalized: sqlx::types::time::OffsetDateTime =
        sqlx::query_scalar("SELECT finalized_at FROM account_terminations WHERE id=$1")
            .bind(termination.id)
            .fetch_one(&db.pool)
            .await?;
    assert!(
        finalized >= fenced,
        "the cutoff must not predate the fenced part of finalization"
    );
    db.close().await
}

#[tokio::test]
async fn postgres_cancel_and_worker_race_has_one_terminal_state() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let account = db.account().await?;
    let service = service(&db, Arc::new(BoundaryFixture::default()))?;
    let termination = request(&service, account).await?;
    db.due(termination.id).await?;
    let proof = ActorProof(account.to_string());
    let (cancel, finalize) = tokio::join!(
        service.cancel(account, &proof, "termination test password"),
        service.finalize(account)
    );
    match (cancel, finalize?) {
        (Ok(()), false) | (Err(Error::Unavailable), true) => {}
        _ => return Err("cancellation and finalization both won or both lost".into()),
    }
    let (cancelled, finalized): (bool, bool) = sqlx::query_as("SELECT cancelled_at IS NOT NULL,finalized_at IS NOT NULL FROM account_terminations WHERE id=$1")
        .bind(termination.id).fetch_one(&db.pool).await?;
    assert_ne!(cancelled, finalized);
    assert_eq!(events(&db).await?, 2);
    db.close().await
}

#[tokio::test]
async fn postgres_grace_period_boundaries() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    for days in [1, 90] {
        let account = db.account().await?;
        let service = Terminations::new(
            db.pool.clone(),
            Config {
                enabled: true,
                grace_days: days,
            },
            Arc::new(BoundaryFixture::default()),
        )?;
        let termination = request(&service, account).await?;
        let seconds:i64 = sqlx::query_scalar("SELECT extract(epoch FROM (scheduled_for-created_at))::bigint FROM account_terminations WHERE id=$1")
            .bind(termination.id).fetch_one(&db.pool).await?;
        assert_eq!(seconds, i64::from(days) * 86400);
    }
    assert!(
        Terminations::new(
            db.pool.clone(),
            Config {
                enabled: true,
                grace_days: 0
            },
            Arc::new(BoundaryFixture::default())
        )
        .is_err()
    );
    db.close().await
}

#[tokio::test]
async fn postgres_held_account_lock_sheds_request_and_cancel_within_mutation_budget() -> TestResult
{
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let account = db.account().await?;
    let service = service(&db, Arc::new(BoundaryFixture::default()))?;
    let pending = request(&service, account).await?;
    let mut holder = db.pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(account)
        .execute(&mut *holder)
        .await?;
    let proof = ActorProof(account.to_string());
    let started = std::time::Instant::now();
    let (requested, cancelled) = tokio::join!(
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            request(&service, account),
        ),
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            service.cancel(account, &proof, "termination test password"),
        ),
    );
    let requested = requested.map_err(|_| "termination request waited past the mutation budget")?;
    let cancelled = cancelled.map_err(|_| "termination cancel waited past the mutation budget")?;
    assert!(started.elapsed() < std::time::Duration::from_secs(6));
    assert!(requested.is_err());
    assert!(cancelled.is_err());
    holder.rollback().await?;
    let cancelled_at: bool =
        sqlx::query_scalar("SELECT cancelled_at IS NOT NULL FROM account_terminations WHERE id=$1")
            .bind(pending.id)
            .fetch_one(&db.pool)
            .await?;
    assert!(!cancelled_at);
    assert_eq!(events(&db).await?, 1);
    db.close().await
}

#[tokio::test]
async fn r7_legacy_tombstone_collision() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let s = service(&db, Arc::new(BoundaryFixture::default()))?;
    let account = db.account().await?;
    db.due(request(&s, account).await?.id).await?;
    sqlx::query("INSERT INTO accounts(email,password_hash,locale) VALUES($1,'pending','en')")
        .bind(format!("terminated+{account}@invalid.oteryn"))
        .execute(&db.pool)
        .await?;
    assert!(
        matches!(s.run_worker(1).await, Ok(WorkerResult { finalized: 1, .. })),
        "legacy address blocked finalization"
    );
    db.close().await
}

#[tokio::test]
async fn r7_closed_backup_available() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let s = service(&db, Arc::new(BoundaryFixture::default()))?;
    let account = db.account().await?;
    sqlx::query("INSERT INTO account_backup_emails(account_id,email,verified_at) VALUES($1,'backup@example.test',now())").bind(account).execute(&db.pool).await?;
    db.due(request(&s, account).await?.id).await?;
    assert!(s.finalize(account).await?);
    assert!(
        crate::accounts::address_available(
            &mut *db.pool.acquire().await?,
            None,
            "backup@example.test"
        )
        .await?,
        "closed backup still reserved"
    );
    db.close().await
}

#[tokio::test]
async fn r7_worker_rotates_failed_row() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let s = service(&db, Arc::new(BoundaryFixture::default()))?;
    let blocked = db.account().await?;
    db.due(request(&s, blocked).await?.id).await?;
    let healthy = db.account().await?;
    db.due(request(&s, healthy).await?.id).await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "ALTER TABLE accounts ADD CHECK (id <> '{blocked}' OR status <> 'closed')"
    )))
    .execute(&db.pool)
    .await?;
    assert!(
        matches!(s.run_worker(1).await, Ok(WorkerResult { blocked: 1, .. })),
        "row error aborted sweep"
    );
    assert_eq!(s.run_worker(1).await?.finalized, 1);
    db.close().await
}

#[tokio::test]
async fn reclaimed_backup_receives_password_reset_for_new_owner() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let s = service(&db, Arc::new(BoundaryFixture::default()))?;
    let old = db.account().await?;
    let email = "reclaimed@example.test";
    sqlx::query(
        "INSERT INTO account_backup_emails(account_id,email,verified_at) VALUES($1,$2,now())",
    )
    .bind(old)
    .bind(email)
    .execute(&db.pool)
    .await?;
    db.due(request(&s, old).await?.id).await?;
    assert!(s.finalize(old).await?);
    let mut tx = db.pool.begin().await?;
    let new = crate::accounts::Accounts::create(&mut tx, email, "unusable", "en")
        .await?
        .ok_or("registration refused")?;
    tx.commit().await?;
    let key = crate::reset::DeliveryKey::parse(&"11".repeat(32)).ok_or("invalid test key")?;
    crate::reset::request(&db.pool, email, &key).await?;
    let delivery: Option<(AccountId,String)> = sqlx::query_as("SELECT r.account_id,r.recovery_email FROM outbox o JOIN account_password_resets r ON r.account_id=(o.payload->>'account_id')::uuid WHERE o.kind='email.password-reset'")
        .fetch_optional(&db.pool).await?;
    assert_eq!(
        delivery,
        Some((new.id, email.to_owned())),
        "reset delivery missing for new owner"
    );
    db.close().await
}

#[tokio::test]
async fn finalization_closes_pending_support_tickets() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let s = service(&db, Arc::new(BoundaryFixture::default()))?;
    let account = db.account().await?;
    sqlx::query("INSERT INTO tickets(account_id,request_key,category,subject) VALUES($1,uuidv7(),'technical','Pending question')").bind(account).execute(&db.pool).await?;
    db.due(request(&s, account).await?.id).await?;
    assert!(s.finalize(account).await?);
    let closed: bool = sqlx::query_scalar(
        "SELECT status='closed' AND closed_at IS NOT NULL FROM tickets WHERE account_id=$1",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    assert!(closed);
    db.close().await
}

#[tokio::test]
async fn last_admin_cannot_terminate() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let s = service(&db, Arc::new(BoundaryFixture::default()))?;
    let account = db.account().await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'").bind(account).execute(&db.pool).await?;
    assert!(matches!(
        request(&s, account).await,
        Err(Error::UnknownState)
    ));
    let other = db.account().await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(other).execute(&db.pool).await?;
    let enroll = || {
        sqlx::query("INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,$2,true)")
            .bind(other)
            .bind([0u8; 32].as_slice())
            .execute(&db.pool)
    };
    assert!(matches!(
        request(&s, account).await,
        Err(Error::UnknownState)
    ));
    enroll().await?;
    sqlx::query("UPDATE accounts SET email_verified_at=NULL WHERE id=$1")
        .bind(other)
        .execute(&db.pool)
        .await?;
    assert!(matches!(
        request(&s, account).await,
        Err(Error::UnknownState)
    ));
    sqlx::query("UPDATE accounts SET email_verified_at=now() WHERE id=$1")
        .bind(other)
        .execute(&db.pool)
        .await?;
    let pending = request(&s, account).await?;
    db.due(pending.id).await?;
    sqlx::query("DELETE FROM account_mfa_totp WHERE account_id=$1")
        .bind(other)
        .execute(&db.pool)
        .await?;
    let worker = service(&db, Arc::new(BoundaryFixture::default()))?;
    assert_eq!(
        worker.run_worker(1).await?,
        WorkerResult {
            finalized: 0,
            blocked: 1
        }
    );
    assert_eq!(
        worker
            .latest_status(account)
            .await?
            .ok_or("missing closure")?
            .platform,
        super::status::PlatformState::Pending
    );
    enroll().await?;
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(other)
        .execute(&db.pool)
        .await?;
    assert!(matches!(
        s.finalize(account).await,
        Err(Error::UnknownState)
    ));
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(other).execute(&db.pool).await?;
    assert_eq!(
        worker.run_worker(1).await?,
        WorkerResult {
            finalized: 1,
            blocked: 0
        }
    );
    assert_eq!(
        worker
            .latest_status(account)
            .await?
            .ok_or("missing closure")?
            .platform,
        super::status::PlatformState::Finalized
    );
    assert_eq!(worker.run_worker(1).await?, WorkerResult::default());
    db.close().await
}

#[tokio::test]
async fn postgres_closure_status_follows_account_lifecycle() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    use super::status::{GameState, PlatformState, operator_status};
    let service = service(&db, Arc::new(BoundaryFixture::default()))?;
    let owner = db.account().await?;
    let other = db.account().await?;
    let first = request(&service, owner).await?;
    let pending = service
        .latest_status(owner)
        .await?
        .ok_or("missing closure")?;
    assert_eq!(pending.id, first.id);
    assert_eq!(pending.platform, PlatformState::Scheduled);
    assert_eq!(service.latest_status(other).await?, None);

    db.due(first.id).await?;
    let due = service
        .latest_status(owner)
        .await?
        .ok_or("missing closure")?;
    assert_eq!(due.platform, PlatformState::Pending);
    assert_eq!(due.game, GameState::Unavailable);
    service
        .cancel(
            owner,
            &ActorProof(owner.to_string()),
            "termination test password",
        )
        .await?;
    let cancelled = service
        .latest_status(owner)
        .await?
        .ok_or("missing closure")?;
    assert_eq!(cancelled.platform, PlatformState::Cancelled);
    assert_eq!(cancelled.game, GameState::NotRequired);

    let second = request(&service, owner).await?;
    db.due(second.id).await?;
    assert!(service.finalize(owner).await?);
    let finalized = service
        .latest_status(owner)
        .await?
        .ok_or("missing closure")?;
    assert_eq!(finalized.id, second.id);
    assert_eq!(finalized.platform, PlatformState::Finalized);
    assert_eq!(finalized.game, GameState::Unavailable);
    assert_eq!(
        operator_status(&db.pool, &second.id.to_string()).await?,
        Some(finalized)
    );
    assert_eq!(
        operator_status(&db.pool, &first.id.to_string()).await?,
        Some(cancelled)
    );
    assert_eq!(
        operator_status(&db.pool, &Uuid::now_v7().to_string()).await?,
        None
    );
    for invalid in ["", "not-a-reference", &second.id.simple().to_string()] {
        assert!(matches!(
            operator_status(&db.pool, invalid).await,
            Err(Error::InvalidInput)
        ));
    }
    db.close().await
}

#[tokio::test]
async fn postgres_disposal_waits_for_closure_and_expires_only_due_tax_rows() -> TestResult {
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required for the retention test")?;
    let account = db.account().await?;
    let other = db.account().await?;
    let service = service(&db, Arc::new(BoundaryFixture::default()))?;
    let retention = retention::Retention(db.pool.clone());
    let closure = request(&service, account).await?;
    let finalized = || {
        sqlx::query_scalar::<_, bool>(
            "SELECT disposed_at IS NOT NULL FROM account_terminations WHERE id=$1",
        )
        .bind(closure.id)
        .fetch_one(&db.pool)
    };
    let security_events = |owner| {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM security_events WHERE account_id=$1")
            .bind(owner)
            .fetch_one(&db.pool)
    };
    for owner in [account, other] {
        sqlx::query("INSERT INTO security_events(account_id,kind,device,ip) VALUES($1,'login_succeeded','fixture device','192.0.2.100')")
            .bind(owner).execute(&db.pool).await?;
    }
    sqlx::query("INSERT INTO account_consents(account_id,document_kind,document_version,ip) VALUES($1,'play_session','v1','192.0.2.100')")
        .bind(account).execute(&db.pool).await?;
    let invitation: Uuid = sqlx::query_scalar(
        "INSERT INTO referral_email_invitations(inviter_id,recipient,kind,created_at,recipient_account_id)
         SELECT $2,email,'new',now()-interval '31 days',id FROM accounts WHERE id=$1 RETURNING id",
    )
    .bind(account)
    .bind(other)
    .fetch_one(&db.pool)
    .await?;
    let ticket: Uuid = sqlx::query_scalar("INSERT INTO tickets(account_id,request_key,category,subject) VALUES($1,uuidv7(),'account','Fixture ticket') RETURNING id")
        .bind(account).fetch_one(&db.pool).await?;
    sqlx::query("INSERT INTO ticket_messages(ticket_id,author_account_id,author_kind,body) VALUES($1,$2,'user','Fixture message')")
        .bind(ticket).bind(account).execute(&db.pool).await?;
    sqlx::query("INSERT INTO outbox(kind,payload,idempotency_key,state) VALUES ('email.verify',jsonb_build_object('account_id',$1::uuid,'token','fixture bearer'),$1::uuid::text,'done')")
        .bind(account).execute(&db.pool).await?;
    // Both the account-only and character signup producers use exactly this
    // payload. Preserve one unaffected account's job as a deletion boundary.
    for (owner, copies) in [(account, 2), (other, 1)] {
        sqlx::query(
            "INSERT INTO outbox(kind,payload,idempotency_key,state)
             SELECT 'email.account_exists',jsonb_build_object('account_id',a.id,'locale',a.locale,'email',a.email),
                    uuidv7()::text,states.state
             FROM accounts a CROSS JOIN (VALUES ('pending'),('done'),('dead')) states(state)
             CROSS JOIN generate_series(1,$2) WHERE a.id=$1",
        )
        .bind(owner).bind(copies).execute(&db.pool).await?;
    }
    let signup_jobs = |owner| {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM outbox WHERE kind='email.account_exists' AND payload->>'account_id'=$1::uuid::text",
        ).bind(owner).fetch_one(&db.pool)
    };
    let recent = Uuid::now_v7();
    let expired = Uuid::now_v7();
    let deferred = Uuid::now_v7();
    let unrelated = Uuid::now_v7();
    for (payment, owner, years) in [
        (recent, account, 4),
        (expired, account, 6),
        (deferred, account, 6),
        (unrelated, other, 6),
    ] {
        sqlx::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state,created_at,updated_at)
                     VALUES($1,$2,'fixture',$1::uuid::text,150,'EUR','succeeded',
                            now()-make_interval(years=>$3),now()-make_interval(years=>$3))")
            .bind(payment).bind(owner).bind(years).execute(&db.pool).await?;
        sqlx::query("INSERT INTO invoices(id,intent_id,account_id,amount,currency,created_at,updated_at)
                     VALUES(uuidv7(),$1,$2,150,'EUR',now()-make_interval(years=>$3),now()-make_interval(years=>$3))")
            .bind(payment).bind(owner).bind(years).execute(&db.pool).await?;
        sqlx::query("INSERT INTO payment_events(id,provider,provider_event_id,intent_id,state,created_at,updated_at)
                     VALUES(uuidv7(),'fixture',$1::uuid::text,$1,'succeeded',
                            now()-make_interval(years=>$2),now()-make_interval(years=>$2))")
            .bind(payment).bind(years).execute(&db.pool).await?;
    }
    sqlx::query(
        "INSERT INTO outbox(kind,payload,idempotency_key,state)
                 VALUES('wallet.top_up','{}',$1::uuid::text,'pending')",
    )
    .bind(deferred)
    .execute(&db.pool)
    .await?;
    assert!(matches!(retention.run(0).await, Err(Error::InvalidInput)));
    assert!(matches!(
        retention.run(1001).await,
        Err(Error::InvalidInput)
    ));
    let Err(bad_input) = sqlx::query("SELECT platform_expire_tax_billing(NULL)")
        .execute(&db.pool)
        .await
    else {
        return Err("SQL disposal must reject a NULL batch size".into());
    };
    assert_eq!(
        bad_input
            .as_database_error()
            .and_then(|e| e.code())
            .as_deref(),
        Some("22023")
    );

    retention.run(10).await?;
    assert!(!finalized().await?);
    assert_eq!(security_events(account).await?, 1);
    db.due(closure.id).await?;
    assert_eq!(service.run_worker(10).await?.finalized, 1);
    retention.run(10).await?;
    assert!(!finalized().await?);
    assert_eq!(security_events(account).await?, 1);
    sqlx::query("UPDATE account_terminations SET finalized_at=now()-interval '720 hours'+interval '5 minutes' WHERE id=$1")
        .bind(closure.id).execute(&db.pool).await?;
    retention.run(10).await?;
    assert!(!finalized().await?);
    assert_eq!(security_events(account).await?, 1);

    sqlx::query(
        "UPDATE account_terminations SET finalized_at=now()-interval '720 hours' WHERE id=$1",
    )
    .bind(closure.id)
    .execute(&db.pool)
    .await?;
    // A failed audit write rolls back disposal and leaves the closure retryable.
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_fixture_disposal_audit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'fixture audit unavailable'; END $$;
         CREATE TRIGGER refuse_fixture_disposal_audit BEFORE INSERT ON audit_log
         FOR EACH ROW WHEN (NEW.action = 'identity.account_disposed')
         EXECUTE FUNCTION refuse_fixture_disposal_audit();",
    )
    .execute(&db.pool)
    .await?;
    assert!(matches!(retention.run(10).await, Err(Error::Database(_))));
    assert!(!finalized().await?);
    assert_eq!(signup_jobs(account).await?, 6);
    assert_eq!(security_events(account).await?, 1);
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT disposal_attempted_at IS NOT NULL FROM account_terminations WHERE id=$1"
        )
        .bind(closure.id)
        .fetch_one(&db.pool)
        .await?
    );
    sqlx::query("DROP TRIGGER refuse_fixture_disposal_audit ON audit_log")
        .execute(&db.pool)
        .await?;
    let session = oteryn_db::test_support::authority_session_fixture(&db.pool, account).await?;
    let (first, second) =
        oteryn_db::test_support::contend_authority_writer(&db.pool, &session, async {
            tokio::join!(retention.run(10), retention.run(10))
        })
        .await?;
    first?;
    second?;
    retention.run(10).await?;
    assert!(finalized().await?);
    assert_eq!(signup_jobs(account).await?, 0);
    assert_eq!(signup_jobs(other).await?, 3);
    // An account already marked disposed before the fix also gets repaired.
    sqlx::query(
        "INSERT INTO outbox(kind,payload,idempotency_key,state)
         VALUES('email.account_exists', jsonb_build_object('account_id',$1::uuid,'locale','en',
                'email','legacy@example.invalid'), uuidv7()::text, 'done')",
    )
    .bind(account)
    .execute(&db.pool)
    .await?;
    retention.run(10).await?;
    assert_eq!(signup_jobs(account).await?, 0);
    assert_eq!(signup_jobs(other).await?, 3);

    assert_eq!(security_events(account).await?, 0);
    assert_eq!(security_events(other).await?, 1);
    assert!(sqlx::query_scalar::<_, bool>("SELECT
        NOT EXISTS (SELECT 1 FROM tickets WHERE id=$1)
        AND NOT EXISTS (SELECT 1 FROM ticket_messages WHERE ticket_id=$1)
        AND NOT EXISTS (SELECT 1 FROM referral_email_invitations WHERE id=$2)
        AND NOT EXISTS (SELECT 1 FROM account_consents WHERE account_id=$3)
        AND NOT EXISTS (SELECT 1 FROM outbox WHERE kind='email.verify' AND idempotency_key=$3::uuid::text)
        AND EXISTS (SELECT 1 FROM account_termination_events WHERE termination_id=$4 AND kind='finalized')
        AND (SELECT disposal_addresses IS NULL FROM account_terminations WHERE id=$4)")
        .bind(ticket).bind(invitation).bind(account).bind(closure.id).fetch_one(&db.pool).await?);
    let kept: (Uuid, Uuid, String, String, i64, String) = sqlx::query_as(
        "SELECT p.account_id,i.account_id,p.provider_reference,e.provider_event_id,i.amount,i.currency
         FROM payment_intents p JOIN invoices i ON i.intent_id=p.id
         JOIN payment_events e ON e.intent_id=p.id WHERE p.id=$1",
    )
    .bind(recent)
    .fetch_one(&db.pool)
    .await?;
    assert_ne!(kept.0, account);
    assert_eq!(kept.0, kept.1);
    assert!(kept.2.starts_with("sha256:"));
    assert!(kept.3.starts_with("sha256:"));
    assert_eq!((kept.4, kept.5.as_str()), (150, "EUR"));
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT FROM payment_intents
         WHERE id=$1 AND account_id=$2 AND tax_expires_at IS NULL)",
        )
        .bind(deferred)
        .bind(account)
        .fetch_one(&db.pool)
        .await?
    );
    sqlx::query(
        "UPDATE outbox SET state='dead'
                 WHERE kind='wallet.top_up' AND idempotency_key=$1::uuid::text",
    )
    .bind(deferred)
    .execute(&db.pool)
    .await?;
    retention.run(10).await?;
    assert!(sqlx::query_scalar::<_, bool>(
        "SELECT NOT EXISTS(SELECT FROM payment_intents WHERE id=$1)
             AND NOT EXISTS(SELECT FROM invoices WHERE intent_id=$1)
             AND NOT EXISTS(SELECT FROM payment_events WHERE intent_id=$1)
             AND NOT EXISTS(SELECT FROM outbox WHERE kind='wallet.top_up' AND idempotency_key=$1::uuid::text)",
    )
    .bind(deferred)
    .fetch_one(&db.pool)
    .await?);
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT
        NOT EXISTS (SELECT 1 FROM payment_intents WHERE id=$1)
        AND NOT EXISTS (SELECT 1 FROM payment_events WHERE intent_id=$1)
        AND NOT EXISTS (SELECT 1 FROM invoices WHERE intent_id=$1)
        AND EXISTS (SELECT 1 FROM payment_intents WHERE id=$2 AND account_id=$3)"
        )
        .bind(expired)
        .bind(unrelated)
        .bind(other)
        .fetch_one(&db.pool)
        .await?
    );
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT FROM account_terminations t JOIN audit_log a
         ON a.id=t.disposal_audit_id WHERE t.id=$1 AND a.action='identity.account_disposed')",
        )
        .bind(closure.id)
        .fetch_one(&db.pool)
        .await?
    );
    let audits: Vec<(String, i64)> = sqlx::query_as(
        "SELECT action,count(*) FROM audit_log WHERE target='platform-retention' AND actor IS NULL
         GROUP BY action ORDER BY action",
    )
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(
        audits,
        [
            ("identity.account_disposed".to_owned(), 1),
            ("identity.tax_billing_expired".to_owned(), 2),
        ]
    );
    db.close().await
}

#[tokio::test]
async fn postgres_disposal_attributes_accepted_staff_invites_to_the_acceptor() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let (acceptor, next_owner, inviter) = (
        db.account().await?,
        db.account().await?,
        db.account().await?,
    );
    let address = "reused-staff-invite@example.test";
    let accepted: Uuid = sqlx::query_scalar(
        "INSERT INTO staff_invitations(inviter,email,role_id,locale,token_hash,created_at,expires_at,accepted_at)
         SELECT $1,$2,id,'en',sha256('accepted'),now()-interval '40 days',
             now()-interval '39 days',now()-interval '40 days'
         FROM roles WHERE key='platform_admin' RETURNING id",
    )
    .bind(inviter)
    .bind(address)
    .fetch_one(&db.pool)
    .await?;
    sqlx::query(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id)
                 VALUES($1,'rbac.invitation.accepted',$2::uuid::text,'{}','{}',uuidv7())",
    )
    .bind(acceptor)
    .bind(accepted)
    .execute(&db.pool)
    .await?;
    sqlx::query("UPDATE accounts SET email=$2 WHERE id=$1")
        .bind(next_owner)
        .bind(address)
        .execute(&db.pool)
        .await?;
    let pending: Uuid = sqlx::query_scalar(
        "INSERT INTO staff_invitations(inviter,email,role_id,locale,token_hash,created_at,expires_at,recipient_account_id)
         SELECT $1,$2,id,'en',sha256('pending'),now()-interval '35 days',now()-interval '34 days',$3
         FROM roles WHERE key='platform_admin' RETURNING id",
    )
    .bind(inviter)
    .bind(address)
    .bind(next_owner)
    .fetch_one(&db.pool)
    .await?;
    let service = service(&db, Arc::new(BoundaryFixture::default()))?;
    let retention = retention::Retention(db.pool.clone());
    let exists = |id| {
        sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT FROM staff_invitations WHERE id=$1)")
            .bind(id)
            .fetch_one(&db.pool)
    };
    for owner in [next_owner, acceptor] {
        let closure = request(&service, owner).await?;
        db.due(closure.id).await?;
        assert_eq!(service.run_worker(10).await?.finalized, 1);
        sqlx::query(
            "UPDATE account_terminations SET finalized_at=now()-interval '31 days' WHERE id=$1",
        )
        .bind(closure.id)
        .execute(&db.pool)
        .await?;
        retention.run(10).await?;
        assert!(!exists(pending).await?);
        assert_eq!(exists(accepted).await?, owner == next_owner);
    }
    db.close().await
}

#[tokio::test]
async fn disposal_retains_surviving_inviter_rewards_and_qualification() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let inviter = db.account().await?;
    let closed = db.account().await?;
    let second = db.account().await?;
    let third = db.account().await?;
    sqlx::query("UPDATE referral_campaign_settings SET enabled=true")
        .execute(&db.pool)
        .await?;
    let mut tx = db.pool.begin().await?;
    sqlx::query("SET LOCAL oteryn.referrals_enabled = 'true'")
        .execute(&mut *tx)
        .await?;
    for invitee in [closed, second, third] {
        sqlx::query("INSERT INTO referral_campaign_invitations(inviter_id,invitee_id,kind) VALUES($1,$2,'new')")
            .bind(inviter).bind(invitee).execute(&mut *tx).await?;
    }
    sqlx::query("SELECT referral_campaign_prepare($1)")
        .bind(vec![inviter, closed, second])
        .execute(&mut *tx)
        .await?;
    for invitee in [closed, second] {
        sqlx::query("SELECT referral_campaign_purchase($1,30,clock_timestamp())")
            .bind(invitee)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("INSERT INTO referral_invitations(id,inviter_id,invitee_id,kind,expires_at,reward_amount,reward_actor,reward_key,claimed_at)
                 VALUES(uuidv7(),$1,$2,'returning',now()+interval '1 day',25,$1,uuidv7(),now()),
                       (uuidv7(),$2,$3,'new',now()+interval '1 day',50,$2,uuidv7(),now())")
        .bind(inviter).bind(closed).bind(third).execute(&mut *tx).await?;
    tx.commit().await?;

    let service = service(&db, Arc::new(BoundaryFixture::default()))?;
    let closure = request(&service, closed).await?;
    db.due(closure.id).await?;
    assert_eq!(service.run_worker(10).await?.finalized, 1);
    sqlx::query(
        "UPDATE account_terminations SET finalized_at=now()-interval '31 days' WHERE id=$1",
    )
    .bind(closure.id)
    .execute(&db.pool)
    .await?;
    let retention = retention::Retention(db.pool.clone());
    retention.run(10).await?;
    retention.run(10).await?;

    let mut tx = db.pool.begin().await?;
    sqlx::query("SET LOCAL oteryn.referrals_enabled = 'true'")
        .execute(&mut *tx)
        .await?;
    for _ in 0..2 {
        sqlx::query("SELECT referral_campaign_purchase($1,30,clock_timestamp())")
            .bind(third)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    let milestones: Vec<String> = sqlx::query_scalar(
        "SELECT kind FROM referral_campaign_rewards WHERE account_id=$1 ORDER BY kind",
    )
    .bind(inviter)
    .fetch_all(&db.pool)
    .await?;
    let legacy: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER(WHERE kind='returning'),
                count(*) FILTER(WHERE claimed_at IS NOT NULL),
                coalesce(sum(reward_amount) FILTER(WHERE claimed_at IS NOT NULL),0)::bigint
         FROM referral_invitations WHERE inviter_id=$1",
    )
    .bind(inviter)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(
        (milestones, legacy),
        (vec!["addon1".into(), "outfit".into()], (1, 1, 1, 25))
    );
    assert!(sqlx::query_scalar::<_, bool>(
        "SELECT NOT EXISTS (SELECT FROM referral_campaign_invitations WHERE $1 IN (inviter_id,invitee_id))
            AND NOT EXISTS (SELECT FROM referral_invitations WHERE $1 IN (inviter_id,invitee_id))",
    ).bind(closed).fetch_one(&db.pool).await?);
    db.close().await
}

#[tokio::test]
async fn residual_signup_mail_survives_a_live_delivery_lease() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let account = db.account().await?;
    let service = service(&db, Arc::new(BoundaryFixture::default()))?;
    let closure = request(&service, account).await?;
    db.due(closure.id).await?;
    assert_eq!(service.run_worker(10).await?.finalized, 1);
    sqlx::query("UPDATE account_terminations SET finalized_at=now()-interval '31 days', disposal_addresses=NULL WHERE id=$1")
        .bind(closure.id).execute(&db.pool).await?;
    let retention = retention::Retention(db.pool.clone());
    retention.run(10).await?;

    let job: Uuid = sqlx::query_scalar(
        "INSERT INTO outbox(kind,payload,idempotency_key) VALUES(
          'email.account_exists',jsonb_build_object('account_id',$1::uuid,'locale','en',
          'email','legacy@example.invalid'),uuidv7()::text) RETURNING id",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    let claimed = oteryn_db::outbox::claim(&db.pool, 1, 600).await?;
    assert_eq!(claimed.first().map(|row| row.id), Some(job));
    retention.run(10).await?;
    assert!(oteryn_db::outbox::finish(&db.pool, &claimed[0], None, false).await?);
    retention.run(10).await?;
    assert!(
        !sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT FROM outbox WHERE id=$1)")
            .bind(job)
            .fetch_one(&db.pool)
            .await?
    );
    db.close().await
}

async fn staff_invite_for_disposal(
    db: &Database,
    email: &str,
    issuer: AccountId,
    accepted_by: Option<AccountId>,
    days_ago: i32,
) -> TestResult<Uuid> {
    staff_invite_fixture(db, email, issuer, accepted_by, days_ago, "en").await
}

async fn staff_invite_fixture(
    db: &Database,
    email: &str,
    issuer: AccountId,
    accepted_by: Option<AccountId>,
    days_ago: i32,
    locale: &str,
) -> TestResult<Uuid> {
    Ok(sqlx::query_scalar(
        "WITH invite AS (
            INSERT INTO staff_invites
                (id,email,role_ids,invited_by,token_hash,locale,created_at,expires_at,accepted_at,accepted_by)
            SELECT id,$1,ARRAY[uuidv7()],$2,sha256(uuid_send(id)),$5,created_at,
                   created_at+interval '48 hours',CASE WHEN $3::uuid IS NOT NULL THEN created_at END,$3
            FROM (SELECT uuidv7() AS id, now()-make_interval(days=>$4) AS created_at) fixture
            RETURNING id
         )
         INSERT INTO outbox(kind,payload,idempotency_key,run_after)
         SELECT 'email.staff-invite',jsonb_build_object('invite',id,'ciphertext',jsonb_build_array(0)),
                id::text,now()+interval '1 day' FROM invite RETURNING idempotency_key::uuid",
    )
    .bind(email)
    .bind(issuer)
    .bind(accepted_by)
    .bind(days_ago)
    .bind(locale)
    .fetch_one(&db.pool)
    .await?)
}

async fn assert_staff_invites(db: &Database, invites: &[Uuid], present: bool) -> TestResult {
    let expected = i64::try_from(invites.len())? * i64::from(present);
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM staff_invites WHERE id=ANY($1)),
                (SELECT count(*) FROM outbox
                 WHERE kind='email.staff-invite' AND idempotency_key=ANY($1::uuid[]::text[]))",
    )
    .bind(invites)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(counts, (expected, expected), "staff invites and their jobs");
    Ok(())
}

async fn make_disposal_due(db: &Database, closure: Uuid) -> TestResult {
    sqlx::query(
        "UPDATE account_terminations SET finalized_at=now()-interval '31 days' WHERE id=$1",
    )
    .bind(closure)
    .execute(&db.pool)
    .await?;
    Ok(())
}

#[tokio::test]
async fn postgres_disposal_erases_attributable_staff_invites() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let subject = db.account().await?;
    let issuer = db.account().await?;
    let cancelled = db.account().await?;
    let service = service(&db, Arc::new(BoundaryFixture::default()))?;
    let retention = retention::Retention(db.pool.clone());
    let address: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
        .bind(subject)
        .fetch_one(&db.pool)
        .await?;
    let backup = "backup@example.test";
    sqlx::query(
        "INSERT INTO account_backup_emails(account_id,email,verified_at) VALUES($1,$2,now())",
    )
    .bind(subject)
    .bind(backup)
    .execute(&db.pool)
    .await?;

    let attributable = [
        staff_invite_for_disposal(&db, &address, issuer, None, 32).await?,
        staff_invite_for_disposal(&db, backup, issuer, None, 32).await?,
        staff_invite_for_disposal(&db, "issued@example.test", subject, None, 32).await?,
        staff_invite_for_disposal(&db, "previous@example.test", issuer, Some(subject), 32).await?,
    ];
    let retained = [
        staff_invite_for_disposal(&db, "unrelated@example.test", issuer, None, 32).await?,
        staff_invite_for_disposal(&db, &address, issuer, None, 30).await?,
        staff_invite_for_disposal(&db, &address, issuer, Some(cancelled), 32).await?,
        staff_invite_for_disposal(&db, "cancelled@example.test", cancelled, None, 32).await?,
    ];
    let closure = request(&service, subject).await?;
    let cancelled_closure = request(&service, cancelled).await?;
    db.due(cancelled_closure.id).await?;
    service
        .cancel(
            cancelled,
            &ActorProof(cancelled.to_string()),
            "termination test password",
        )
        .await?;
    db.due(closure.id).await?;
    assert!(service.finalize(subject).await?);

    assert!(matches!(retention.run(0).await, Err(Error::InvalidInput)));
    retention.run(10).await?;
    assert_staff_invites(&db, &attributable, true).await?;
    make_disposal_due(&db, closure.id).await?;
    retention.run(10).await?;
    assert_staff_invites(&db, &attributable, false).await?;
    assert_staff_invites(&db, &retained, true).await?;
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT t.disposed_at IS NOT NULL AND t.disposal_addresses IS NULL
         FROM account_terminations t JOIN audit_log a ON a.id=t.disposal_audit_id
         WHERE t.id=$1 AND a.action='identity.account_disposed'",
        )
        .bind(closure.id)
        .fetch_one(&db.pool)
        .await?
    );
    db.close().await
}

#[tokio::test]
async fn finalization_releases_former_primary_address_for_registration() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let account = db.account().await?;
    let old_email = "former@example.invalid";
    sqlx::query("INSERT INTO account_email_changes(account_id,kind,old_email,new_email,
        confirmation_hash,revert_hash,immediate,apply_after,expires_at,revert_until,applied_at)
        SELECT id,'primary',$2,email,sha256('confirm'),sha256('revert'),true,
            now()-interval '16 days',now()-interval '8 days',now()+interval '14 days',now()-interval '16 days'
        FROM accounts WHERE id=$1")
        .bind(account).bind(old_email).execute(&db.pool).await?;
    let boundary = Arc::new(BoundaryFixture::default());
    let service = service(&db, boundary.clone())?;
    let termination = request(&service, account).await?;
    db.due(termination.id).await?;
    boundary.fail_revoke.store(true, Ordering::SeqCst);
    assert_eq!(service.run_worker(1).await?.blocked, 1);
    let mut claim = db.pool.begin().await?;
    assert!(
        crate::accounts::Accounts::create(&mut claim, old_email, "unused", "en")
            .await?
            .is_none()
    );
    claim.commit().await?;
    boundary.fail_revoke.store(false, Ordering::SeqCst);
    assert_eq!(service.run_worker(1).await?.finalized, 1);
    let mut claim = db.pool.begin().await?;
    let new_owner = crate::accounts::Accounts::create(&mut claim, old_email, "unused", "en")
        .await?
        .ok_or("closed account still reserves its former primary address")?;
    claim.commit().await?;
    assert_ne!(new_owner.id, account);
    assert_eq!(
        crate::accounts::Accounts {
            pool: db.pool.clone()
        }
        .find_by_email(old_email)
        .await?
        .map(|record| record.id),
        Some(new_owner.id)
    );
    db.close().await
}

#[tokio::test]
async fn a_refused_closure_releases_its_account_before_the_worker_returns() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let account = db.account().await?;
    let boundary = Arc::new(BoundaryFixture::default());
    let service = service(&db, boundary.clone())?;
    let termination = request(&service, account).await?;
    db.due(termination.id).await?;
    boundary.blocked.store(true, Ordering::SeqCst);
    let mut rotated: OffsetDateTime =
        sqlx::query_scalar("SELECT updated_at FROM account_terminations WHERE id=$1")
            .bind(termination.id)
            .fetch_one(&db.pool)
            .await?;
    for _ in 0..20 {
        assert_eq!(service.run_worker(1).await?.blocked, 1);
        let mut tx = db.pool.begin().await?;
        let next: OffsetDateTime = sqlx::query_scalar(
            "SELECT t.updated_at FROM account_terminations t JOIN accounts a ON a.id=t.account_id
             WHERE t.id=$1 FOR UPDATE OF a,t NOWAIT",
        )
        .bind(termination.id)
        .fetch_one(&mut *tx)
        .await?;
        tx.rollback().await?;
        assert!(next > rotated, "a refused row must move to the end");
        rotated = next;
    }
    boundary.blocked.store(false, Ordering::SeqCst);
    assert_eq!(service.run_worker(1).await?.finalized, 1);
    db.close().await
}

#[tokio::test]
async fn contested_closure_allows_later_account_to_finalize() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let first = db.account().await?;
    let second = db.account().await?;
    let service = service(&db, Arc::new(BoundaryFixture::default()))?;
    for account in [first, second] {
        let t = request(&service, account).await?;
        db.due(t.id).await?;
    }
    let mut lock = db.pool.begin().await?;
    super::lock(&mut lock, first)
        .await?
        .ok_or("missing account")?;
    let restarted = self::service(&db, Arc::new(BoundaryFixture::default()))?;
    let (left, right) = tokio::time::timeout(std::time::Duration::from_secs(12), async {
        tokio::join!(service.run_worker(1), restarted.run_worker(1))
    })
    .await?;
    assert_eq!(left?.finalized + right?.finalized, 1);
    let closed: Uuid = sqlx::query_scalar("SELECT id FROM accounts WHERE status='closed'")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(closed, second);
    lock.rollback().await?;
    assert_eq!(restarted.run_worker(1).await?.finalized, 1);
    assert_eq!(restarted.run_worker(1).await?.finalized, 0);
    db.close().await
}

#[tokio::test]
async fn disposal_preserves_previous_mailbox_owner_invitations_until_their_closure() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let former = db.account().await?;
    let later = db.account().await?;
    let inviter = db.account().await?;
    let service = service(&db, Arc::new(BoundaryFixture::default()))?;
    let retention = retention::Retention(db.pool.clone());

    // Legacy rows carry no explicit recipient ID. Re-create the transaction
    // timestamp of the returning bind and the staff acceptance audit evidence.
    let mut tx = db.pool.begin().await?;
    sqlx::query(
        "INSERT INTO referral_campaign_invitations(inviter_id,invitee_id,kind,created_at)
                 VALUES($1,$2,'returning',now()-interval '40 days')",
    )
    .bind(inviter)
    .bind(former)
    .execute(&mut *tx)
    .await?;
    let referral: Uuid = sqlx::query_scalar(
        "INSERT INTO referral_email_invitations(inviter_id,recipient,kind,created_at)
         SELECT $1,email,'returning',now()-interval '40 days' FROM accounts WHERE id=$2 RETURNING id",
    )
    .bind(inviter).bind(former).fetch_one(&mut *tx).await?;
    sqlx::query("INSERT INTO referral_email_attempts(invitation_id,inviter_id) VALUES($1,$2)")
        .bind(referral)
        .bind(inviter)
        .execute(&mut *tx)
        .await?;
    let staff: Uuid = sqlx::query_scalar(
        "INSERT INTO staff_invitations(inviter,email,role_id,locale,token_hash,created_at,expires_at,accepted_at)
         SELECT $1,email,(SELECT id FROM roles ORDER BY id LIMIT 1),'en',
                sha256(convert_to(id::text,'UTF8')),now()-interval '40 days',
                now()-interval '33 days',now()-interval '39 days'
         FROM accounts WHERE id=$2 RETURNING id",
    )
    .bind(inviter).bind(former).fetch_one(&mut *tx).await?;
    sqlx::query(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id)
                 VALUES($1,'rbac.invitation.accepted',$2,'null','{}',uuidv7())",
    )
    .bind(former)
    .bind(staff.to_string())
    .execute(&mut *tx)
    .await?;

    let mailbox: String = sqlx::query_scalar(
        "INSERT INTO account_email_changes(account_id,kind,old_email,new_email,confirmation_hash,
             revert_hash,immediate,apply_after,expires_at,revert_until,confirmed_at,applied_at)
         SELECT id,'primary',email,'former@example.test',sha256(convert_to('confirm','UTF8')),
                sha256(convert_to('revert','UTF8')),true,now()-interval '39 days',now(),
                now(),now()-interval '39 days',now()-interval '39 days'
         FROM accounts WHERE id=$1 RETURNING old_email",
    )
    .bind(former)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query("UPDATE accounts SET email='former@example.test' WHERE id=$1")
        .bind(former)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE accounts SET email=$2 WHERE id=$1")
        .bind(later)
        .bind(&mailbox)
        .execute(&mut *tx)
        .await?;
    let later_invite: Uuid = sqlx::query_scalar(
        "INSERT INTO referral_email_invitations(inviter_id,recipient,kind,created_at,recipient_account_id)
         VALUES($1,$2,'new',now()-interval '32 days',$3) RETURNING id",
    )
    .bind(inviter).bind(&mailbox).bind(later).fetch_one(&mut *tx).await?;
    tx.commit().await?;

    let invitation_counts = || {
        sqlx::query_as::<_, (i64, i64, i64, i64)>(
            "SELECT (SELECT count(*) FROM referral_email_invitations WHERE id=$1),
                    (SELECT count(*) FROM referral_email_attempts WHERE invitation_id=$1),
                    (SELECT count(*) FROM staff_invitations WHERE id=$2),
                    (SELECT count(*) FROM referral_email_invitations WHERE id=$3)",
        )
        .bind(referral)
        .bind(staff)
        .bind(later_invite)
        .fetch_one(&db.pool)
    };
    for (owner, expected) in [(later, (1, 1, 1, 0)), (former, (0, 0, 0, 0))] {
        let closure = request(&service, owner).await?;
        db.due(closure.id).await?;
        assert_eq!(service.run_worker(10).await?.finalized, 1);
        let before = invitation_counts().await?;
        retention.run(10).await?;
        assert_eq!(
            invitation_counts().await?,
            before,
            "retention period still open"
        );
        sqlx::query(
            "UPDATE account_terminations SET created_at=now()-interval '47 days',
                     scheduled_for=now()-interval '32 days',finalized_at=now()-interval '31 days'
                     WHERE id=$1",
        )
        .bind(closure.id)
        .execute(&db.pool)
        .await?;
        retention.run(10).await?;
        assert_eq!(invitation_counts().await?, expected);
    }

    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT FROM audit_log WHERE actor=$1 AND target=$2)",
        )
        .bind(former)
        .bind(staff.to_string())
        .fetch_one(&db.pool)
        .await?
    );
    db.close().await
}

#[tokio::test]
async fn postgres_disposal_defers_for_staff_invite_delivery_lease() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let subject = db.account().await?;
    let invite =
        staff_invite_for_disposal(&db, "recipient@example.test", subject, None, 32).await?;
    let service = service(&db, Arc::new(BoundaryFixture::default()))?;
    let closure = request(&service, subject).await?;
    db.due(closure.id).await?;
    assert!(service.finalize(subject).await?);
    make_disposal_due(&db, closure.id).await?;

    let job: Uuid = sqlx::query_scalar(
        "UPDATE outbox SET run_after='-infinity'
         WHERE kind='email.staff-invite' AND idempotency_key=$1 RETURNING id",
    )
    .bind(invite.to_string())
    .fetch_one(&db.pool)
    .await?;
    let retention = retention::Retention(db.pool.clone());
    let mut lock = db.pool.begin().await?;
    sqlx::query("SELECT id FROM outbox WHERE id=$1 FOR UPDATE")
        .bind(job)
        .execute(&mut *lock)
        .await?;
    retention.run(10).await?;
    assert_staff_invites(&db, &[invite], true).await?;
    lock.rollback().await?;

    let claims = oteryn_db::outbox::claim(&db.pool, 1, 600).await?;
    assert_eq!(claims.first().map(|claim| claim.id), Some(job));
    retention.run(10).await?;
    assert_staff_invites(&db, &[invite], true).await?;
    assert!(sqlx::query_scalar::<_, bool>(
        "SELECT disposed_at IS NULL AND disposal_addresses IS NOT NULL AND disposal_attempted_at IS NOT NULL
         FROM account_terminations WHERE id=$1",
    )
    .bind(closure.id)
    .fetch_one(&db.pool)
    .await?);
    assert!(oteryn_db::outbox::finish(&db.pool, &claims[0], None, false).await?);
    retention.run(10).await?;
    assert_staff_invites(&db, &[invite], false).await?;
    db.close().await
}

#[tokio::test]
async fn postgres_retention_repairs_staff_invites_after_older_disposal() -> TestResult {
    use oteryn_db::outbox::{self, Cleanup};

    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let subject = db.account().await?;
    let survivor = db.account().await?;
    let other_issuer = db.account().await?;
    let former_address: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
        .bind(subject)
        .fetch_one(&db.pool)
        .await?;
    let issued =
        staff_invite_for_disposal(&db, "recipient@example.test", subject, None, 32).await?;
    let accepted =
        staff_invite_for_disposal(&db, &former_address, survivor, Some(subject), 32).await?;
    let addressed = staff_invite_for_disposal(&db, &former_address, survivor, None, 32).await?;
    let same_address =
        staff_invite_for_disposal(&db, &former_address, other_issuer, Some(survivor), 32).await?;
    let jobless = staff_invite_for_disposal(&db, "pruned@example.test", subject, None, 32).await?;
    sqlx::query(
        "UPDATE outbox SET kind='unrelated.test' WHERE kind='email.staff-invite' AND idempotency_key=$1",
    )
    .bind(jobless.to_string())
    .execute(&db.pool)
    .await?;
    sqlx::query("UPDATE staff_invites SET locale='pl' WHERE id=$1")
        .bind(issued)
        .execute(&db.pool)
        .await?;

    let service = service(&db, Arc::new(BoundaryFixture::default()))?;
    let closure = request(&service, subject).await?;
    db.due(closure.id).await?;
    assert!(service.finalize(subject).await?);
    make_disposal_due(&db, closure.id).await?;

    let job: Uuid = sqlx::query_scalar(
        "UPDATE outbox SET run_after='-infinity'
         WHERE kind='email.staff-invite' AND idempotency_key=$1 RETURNING id",
    )
    .bind(issued.to_string())
    .fetch_one(&db.pool)
    .await?;
    let claims = outbox::claim(&db.pool, 1, 600).await?;
    assert_eq!(claims.first().map(|claim| claim.id), Some(job));

    // An older disposal anonymized the account but left its staff invites.
    sqlx::query(
        "WITH audit AS (
             INSERT INTO audit_log(id,action,target,before,after,request_id)
             VALUES (uuidv7(),'identity.account_disposed','platform-retention','{}','{}',uuidv7())
             RETURNING id
         )
         UPDATE account_terminations
         SET disposed_at=now(),disposal_addresses=NULL,disposal_audit_id=(SELECT id FROM audit)
         WHERE id=$1",
    )
    .bind(closure.id)
    .execute(&db.pool)
    .await?;
    let marker = || {
        sqlx::query_as::<_, (OffsetDateTime, Uuid)>(
            "SELECT disposed_at,disposal_audit_id FROM account_terminations
             WHERE id=$1 AND disposal_addresses IS NULL",
        )
        .bind(closure.id)
        .fetch_one(&db.pool)
    };
    let disposed = marker().await?;
    assert_staff_invites(&db, &[issued, accepted, addressed, same_address], true).await?;

    let token = "a".repeat(64);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,sudo_until)
         VALUES(sha256(convert_to($1,'UTF8')),$2,$3,'retention export test',
                now()+interval '1 hour',now()+interval '1 day',now()+interval '5 minutes')",
    )
    .bind(&token)
    .bind(survivor)
    .bind("c".repeat(64))
    .execute(&db.pool)
    .await?;
    let export_has_accepted = async || {
        let payload = crate::export::download(
            &db.pool,
            &crate::export::ExportConfig { enabled: true },
            &token,
        )
        .await
        .map_err(|status| format!("account export returned {status}"))?;
        let invites = payload["staff_invites"]
            .as_array()
            .ok_or("missing staff_invites export")?;
        assert!(
            invites
                .iter()
                .any(|row| row["id"] == same_address.to_string())
        );
        Ok::<_, Box<dyn std::error::Error>>(
            invites.iter().any(|row| row["id"] == accepted.to_string()),
        )
    };
    assert!(export_has_accepted().await?);

    let worker = retention::Retention(Database::connect(&url, &db.schema).await?);
    assert!(matches!(worker.run(1001).await, Err(Error::InvalidInput)));
    let mut lock = db.pool.begin().await?;
    sqlx::query(
        "SELECT id FROM outbox WHERE kind='email.staff-invite' AND idempotency_key=$1 FOR UPDATE",
    )
    .bind(accepted.to_string())
    .execute(&mut *lock)
    .await?;
    worker.clean().await?;
    assert_staff_invites(&db, &[issued, accepted, same_address], true).await?;
    // The subject held the address at issuance and never accepted elsewhere.
    assert_staff_invites(&db, &[addressed], false).await?;
    assert!(
        !sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM staff_invites WHERE id=$1)")
            .bind(jobless)
            .fetch_one(&db.pool)
            .await?
    );
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM outbox WHERE kind='unrelated.test' AND idempotency_key=$1)",
        )
        .bind(jobless.to_string())
        .fetch_one(&db.pool)
        .await?
    );
    lock.rollback().await?;

    worker.clean().await?;
    assert_staff_invites(&db, &[accepted], false).await?;
    assert_staff_invites(&db, &[issued, same_address], true).await?;
    assert!(!export_has_accepted().await?);
    worker.0.close().await;
    assert!(outbox::finish(&db.pool, &claims[0], None, false).await?);

    let restarted = retention::Retention(Database::connect(&url, &db.schema).await?);
    restarted.clean().await?;
    restarted.clean().await?;
    assert_staff_invites(&db, &[accepted, issued], false).await?;
    assert_staff_invites(&db, &[same_address], true).await?;
    assert_eq!(marker().await?, disposed);
    let audits: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM audit_log WHERE action='identity.account_disposed'")
            .fetch_all(&db.pool)
            .await?;
    assert_eq!(audits, [disposed.1]);
    restarted.0.close().await;
    db.close().await
}

#[tokio::test]
async fn postgres_finalization_cutoff_follows_the_issuance_fence() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let recipient = db.account().await?;
    let issuer = db.account().await?;
    let service = service(&db, Arc::new(BoundaryFixture::default()))?;
    let closure = request(&service, recipient).await?;
    db.due(closure.id).await?;

    // Hold a lock only the closing transaction takes, after it has started.
    let mut issuance = db.pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('admin-control-http',0))")
        .execute(&mut *issuance)
        .await?;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *issuance)
        .await?;
    let (finalized, issued) = tokio::join!(service.run_worker(1), async {
        // Wait until the closing transaction is blocked behind this issuance.
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT FROM pg_stat_activity
                     WHERE $1=ANY(pg_blocking_pids(pid)))",
                )
                .bind(pid)
                .fetch_one(&db.pool)
                .await?;
                if waiting {
                    return Ok::<_, sqlx::Error>(());
                }
                tokio::task::yield_now().await;
            }
        })
        .await??;

        // Same INSERT timestamp and ownership trigger as the admin producer.
        let (invite, owner): (Uuid, Option<Uuid>) = sqlx::query_as(
            "INSERT INTO staff_invites(id,email,role_ids,invited_by,token_hash,locale,created_at,expires_at)
             SELECT $1,email,ARRAY[uuidv7()],$2,sha256(uuid_send($1)),'pl',
                    statement_timestamp(),statement_timestamp()+interval '48 hours'
             FROM accounts WHERE id=$3 RETURNING id,recipient_at_issuance",
        )
        .bind(Uuid::now_v7())
        .bind(issuer)
        .bind(recipient)
        .fetch_one(&mut *issuance)
        .await?;
        assert_eq!(owner, Some(recipient));
        issuance.commit().await?;
        Ok::<_, Box<dyn std::error::Error>>(invite)
    });
    let invite = issued?;
    assert_eq!(finalized?.finalized, 1);
    let ordered: bool = sqlx::query_scalar(
        "SELECT i.created_at <= t.finalized_at FROM staff_invites i
         JOIN account_terminations t ON t.account_id=i.recipient_at_issuance WHERE i.id=$1",
    )
    .bind(invite)
    .fetch_one(&db.pool)
    .await?;
    assert!(ordered, "closure cutoff predates the serialized issuance");
    let mut age = db.pool.begin().await?;
    sqlx::query(
        "UPDATE staff_invites SET created_at=created_at-interval '31 days',
         expires_at=expires_at-interval '31 days' WHERE id=$1",
    )
    .bind(invite)
    .execute(&mut *age)
    .await?;
    sqlx::query(
        "UPDATE account_terminations SET finalized_at=finalized_at-interval '31 days' WHERE id=$1",
    )
    .bind(closure.id)
    .execute(&mut *age)
    .await?;
    age.commit().await?;
    retention::Retention(db.pool.clone()).run(1).await?;
    assert_staff_invites(&db, &[invite], false).await?;
    db.close().await
}

#[tokio::test]
async fn postgres_legacy_staff_invite_erasure_requires_verified_ids() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let subject = db.account().await?;
    let issuer = db.account().await?;
    let service = service(&db, Arc::new(BoundaryFixture::default()))?;
    let closure = request(&service, subject).await?;
    db.due(closure.id).await?;
    assert!(service.finalize(subject).await?);
    make_disposal_due(&db, closure.id).await?;

    let verified = staff_invite_for_disposal(&db, "legacy@example.test", issuer, None, 32).await?;
    let unverified =
        staff_invite_for_disposal(&db, "unverified@example.test", issuer, None, 32).await?;
    let after_cutoff =
        staff_invite_for_disposal(&db, "legacy@example.test", issuer, None, 30).await?;
    let erase = |ids: Option<Vec<Option<Uuid>>>| {
        sqlx::query_scalar::<_, bool>("SELECT platform_erase_legacy_staff_invites($1,$2)")
            .bind(closure.id)
            .bind(ids)
            .fetch_one(&db.pool)
    };
    assert!(!erase(Some(vec![Some(verified)])).await?);
    assert_staff_invites(&db, &[verified, unverified, after_cutoff], true).await?;

    // Simulate an earlier disposal that left these invites behind. The
    // fixture addresses cannot be attributed using the closure's digests.
    let retention = retention::Retention(db.pool.clone());
    retention.run(10).await?;
    let audit_id: Uuid = sqlx::query_scalar(
        "SELECT disposal_audit_id FROM account_terminations
         WHERE id=$1 AND disposed_at IS NOT NULL AND disposal_addresses IS NULL",
    )
    .bind(closure.id)
    .fetch_one(&db.pool)
    .await?;
    for invalid in [
        None,
        Some(vec![]),
        Some(vec![None]),
        Some(vec![Some(verified); 101]),
    ] {
        let Err(error) = erase(invalid).await else {
            return Err("legacy erasure must reject invalid target IDs".into());
        };
        assert_eq!(
            error.as_database_error().and_then(|e| e.code()).as_deref(),
            Some("22023")
        );
    }
    assert_staff_invites(&db, &[verified, unverified, after_cutoff], true).await?;
    let targets = Some(vec![Some(verified), Some(after_cutoff)]);
    assert!(erase(targets.clone()).await?);
    assert!(!erase(targets).await?);
    assert_staff_invites(&db, &[verified], false).await?;
    assert_staff_invites(&db, &[unverified, after_cutoff], true).await?;
    let audits: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM audit_log WHERE action='identity.account_disposed'")
            .fetch_all(&db.pool)
            .await?;
    assert_eq!(audits, [audit_id]);
    db.close().await
}

type EmailChangeFuture<'a, T> =
    Pin<Box<dyn Future<Output = std::result::Result<T, sqlx::Error>> + Send + 'a>>;

impl crate::email_change::Security for BoundaryFixture {
    fn prepare_recovery<'a>(
        &'a self,
        _: &'a PgPool,
        _: Option<AccountId>,
        raw: &'a str,
        _: bool,
    ) -> EmailChangeFuture<'a, Option<String>> {
        Box::pin(async move { Ok(Some(raw.to_owned())) })
    }

    fn proof<'a>(
        &'a self,
        _: &'a mut sqlx::PgConnection,
        account: AccountId,
        _: bool,
        proof: &'a str,
        _: bool,
    ) -> EmailChangeFuture<'a, Option<crate::email_change::VerifiedProof>> {
        Box::pin(async move {
            Ok((proof == account.to_string())
                .then_some(crate::email_change::VerifiedProof::Current))
        })
    }

    fn revoke<'a>(
        &'a self,
        _: &'a mut sqlx::PgConnection,
        _: AccountId,
    ) -> EmailChangeFuture<'a, bool> {
        Box::pin(async { Ok(true) })
    }
}

#[tokio::test]
async fn postgres_reassigned_address_disposal_uses_invite_issuance_owner() -> TestResult {
    use crate::{
        accounts::Accounts,
        email_change::{Outcome, Request, Service},
        export::{self, ExportConfig},
    };
    use oteryn_db::outbox::Cleanup;
    use sha2::{Digest, Sha256};

    for (locale, later_holder_first) in [("en", false), ("pl", true)] {
        let db = Database::new().await?.ok_or("PostgreSQL required")?;
        let original_holder = db.account().await?;
        sqlx::query("UPDATE accounts SET locale=$2 WHERE id=$1")
            .bind(original_holder)
            .bind(locale)
            .execute(&db.pool)
            .await?;
        let issuer = db.account().await?;
        let issuer_session = "a".repeat(64);
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,
                                      idle_expires_at,absolute_expires_at,sudo_until)
             VALUES($1,$2,$3,'invite export test',now()+interval '1 hour',
                    now()+interval '1 day',now()+interval '5 minutes')",
        )
        .bind(Sha256::digest(issuer_session.as_bytes()).to_vec())
        .bind(issuer)
        .bind("b".repeat(64))
        .execute(&db.pool)
        .await?;
        let address: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
            .bind(original_holder)
            .fetch_one(&db.pool)
            .await?;
        let historical = staff_invite_fixture(&db, &address, issuer, None, 33, locale).await?;

        // The replacement address has no verified owner at issuance.
        let replacement = "replacement@example.invalid";
        let unowned = staff_invite_fixture(&db, replacement, issuer, None, 32, locale).await?;

        let authority = Arc::new(BoundaryFixture::default());
        let email_change = Service {
            pool: db.pool.clone(),
            enabled: true,
            security: authority.clone(),
            origin: "https://portal.example.invalid".into(),
        };
        let change = Request {
            email: replacement.into(),
            email_confirmation: replacement.into(),
            current_password: "termination test password".into(),
            proof: original_holder.to_string(),
            recovery: true,
            ..Request::default()
        };
        assert_eq!(
            email_change.request(original_holder, change).await?,
            Outcome::Requested
        );
        let body: String = sqlx::query_scalar(
            "SELECT body FROM account_email_change_mail WHERE recipient='replacement@example.invalid'",
        )
        .fetch_one(&db.pool)
        .await?;
        let token = body
            .split_whitespace()
            .find_map(|part| {
                part.strip_prefix("https://portal.example.invalid/email-change/confirm/")
            })
            .ok_or("expected confirmation link")?;
        assert_eq!(email_change.confirm(token).await?, Outcome::Changed);
        assert_eq!(email_change.confirm(token).await?, Outcome::Refused);

        let mut tx = db.pool.begin().await?;
        assert!(
            Accounts::create(&mut tx, &address, "unused", locale)
                .await?
                .is_none()
        );
        tx.rollback().await?;
        // Advance the reservation past its revert deadline without waiting 30 days.
        sqlx::query(
            "UPDATE account_email_changes SET revert_until=clock_timestamp() WHERE account_id=$1",
        )
        .bind(original_holder)
        .execute(&db.pool)
        .await?;
        let mut tx = db.pool.begin().await?;
        let later_holder = Accounts::create(
            &mut tx,
            &address,
            &password::hash("termination test password")?,
            locale,
        )
        .await?
        .ok_or("address should be available after reservation expiry")?
        .id;
        assert!(Accounts::mark_verified(&mut tx, later_holder).await?);
        tx.commit().await?;
        let recent = staff_invite_fixture(&db, &address, issuer, None, 32, locale).await?;

        let exported_invites = || async {
            let document =
                export::download(&db.pool, &ExportConfig { enabled: true }, &issuer_session)
                    .await
                    .map_err(|status| format!("issuer export failed with {status}"))?;
            let records = document["staff_invites"]
                .as_array()
                .ok_or("issuer export missing staff invites")?;
            let mut ids: Vec<Uuid> = records
                .iter()
                .map(|row| serde_json::from_value(row["id"].clone()))
                .collect::<std::result::Result<_, _>>()?;
            ids.sort_unstable();
            Ok::<_, Box<dyn std::error::Error>>(ids)
        };
        assert_eq!(exported_invites().await?, [historical, unowned, recent]);

        let terminations = service(&db, authority)?;
        let (first, second) = if later_holder_first {
            (later_holder, original_holder)
        } else {
            (original_holder, later_holder)
        };
        for (account, still_open) in [(first, Some(second)), (second, None)] {
            let closure = request(&terminations, account).await?;
            db.due(closure.id).await?;
            assert_eq!(terminations.run_worker(10).await?.finalized, 1);
            make_disposal_due(&db, closure.id).await?;

            // Use a fresh connection pool for the separate retention worker.
            let options = (*db.pool.connect_options())
                .clone()
                .options([("search_path", db.schema.as_str())]);
            let worker_pool = PgPool::connect_with(options).await?;
            let retention = retention::Retention(worker_pool.clone());
            retention.clean().await?;
            retention.clean().await?;
            worker_pool.close().await;

            assert_staff_invites(&db, &[historical], still_open == Some(original_holder)).await?;
            assert_staff_invites(&db, &[recent], still_open == Some(later_holder)).await?;
            assert_staff_invites(&db, &[unowned], true).await?;
            let expected_export = match still_open {
                Some(holder) if holder == original_holder => vec![historical, unowned],
                Some(_) => vec![unowned, recent],
                None => vec![unowned],
            };
            assert_eq!(exported_invites().await?, expected_export);
            if still_open == Some(original_holder) {
                let removed: bool =
                    sqlx::query_scalar("SELECT platform_erase_legacy_staff_invites($1,$2)")
                        .bind(closure.id)
                        .bind([historical])
                        .fetch_one(&db.pool)
                        .await?;
                assert!(!removed);
                assert_staff_invites(&db, &[historical], true).await?;
            }
            assert!(
                sqlx::query_scalar::<_, bool>(
                    "SELECT disposed_at IS NOT NULL AND disposal_audit_id IS NOT NULL
                 FROM account_terminations WHERE id=$1",
                )
                .bind(closure.id)
                .fetch_one(&db.pool)
                .await?
            );
        }
        db.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn postgres_older_and_ambiguous_staff_invites_need_independent_attribution() -> TestResult {
    let db = Database::open().await?.ok_or("PostgreSQL required")?;
    let before_issuance_capture = sqlx::migrate::Migrator {
        migrations: std::borrow::Cow::Owned(
            oteryn_db::MIGRATOR
                .iter()
                .filter(|migration| migration.version < 20261218100200)
                .cloned()
                .collect(),
        ),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    before_issuance_capture.run(&db.pool).await?;
    let subject = db.account().await?;
    let issuer = db.account().await?;
    let address: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
        .bind(subject)
        .fetch_one(&db.pool)
        .await?;
    let older = staff_invite_for_disposal(&db, &address, issuer, None, 33).await?;

    // Upgrade a populated schema. Current addresses cannot backfill ownership evidence.
    oteryn_db::migrate(&db.pool).await?;
    sqlx::query(
        "INSERT INTO account_backup_emails(account_id,email,verified_at) VALUES($1,$2,now())",
    )
    .bind(issuer)
    .bind(&address)
    .execute(&db.pool)
    .await?;
    let ambiguous = staff_invite_for_disposal(&db, &address, issuer, None, 32).await?;

    let terminations = service(&db, Arc::new(BoundaryFixture::default()))?;
    let closure = request(&terminations, subject).await?;
    db.due(closure.id).await?;
    assert_eq!(terminations.run_worker(10).await?.finalized, 1);
    make_disposal_due(&db, closure.id).await?;
    let retention = retention::Retention(db.pool.clone());
    retention.run(10).await?;
    assert_staff_invites(&db, &[older, ambiguous], true).await?;

    let erase = || {
        sqlx::query_scalar::<_, bool>("SELECT platform_erase_legacy_staff_invites($1,$2)")
            .bind(closure.id)
            .bind([older])
            .fetch_one(&db.pool)
    };
    assert!(erase().await?);
    assert!(!erase().await?);
    assert_staff_invites(&db, &[older], false).await?;
    assert_staff_invites(&db, &[ambiguous], true).await?;
    db.close().await
}

#[tokio::test]
async fn postgres_retention_redacts_expired_staff_invite_for_later_verified_recipient() -> TestResult
{
    use crate::{
        accounts::{Accounts, valid_bare_email},
        export::{self, ExportConfig},
        verify,
    };
    use oteryn_db::outbox::{self, Cleanup};
    use sha2::{Digest, Sha256};

    for locale in ["en", "pl"] {
        let db = Database::open().await?.ok_or("PostgreSQL required")?;
        let before_redaction = sqlx::migrate::Migrator {
            migrations: std::borrow::Cow::Owned(
                oteryn_db::MIGRATOR
                    .iter()
                    .filter(|migration| migration.version < 20261218100300)
                    .cloned()
                    .collect(),
            ),
            ..sqlx::migrate::Migrator::DEFAULT
        };
        before_redaction.run(&db.pool).await?;
        let issuer = db.account().await?;
        let address = "pending@example.test";
        let mut signup = db.pool.begin().await?;
        let subject = Accounts::create(
            &mut signup,
            address,
            &password::hash("termination test password")?,
            locale,
        )
        .await?
        .ok_or("expected a pending account")?
        .id;
        verify::issue(&mut signup, subject, locale).await?;
        signup.commit().await?;
        let token: String = sqlx::query_scalar(
            "SELECT payload->>'token' FROM outbox WHERE kind='email.verify'
             AND payload->>'account_id'=$1",
        )
        .bind(subject.to_string())
        .fetch_one(&db.pool)
        .await?;
        let invite = staff_invite_fixture(&db, address, issuer, None, 0, locale).await?;
        let request_key = Uuid::now_v7();
        sqlx::query("UPDATE staff_invites SET request_key=$2 WHERE id=$1")
            .bind(invite)
            .bind(request_key)
            .execute(&db.pool)
            .await?;
        let legacy =
            staff_invite_fixture(&db, "legacy@example.test", issuer, None, 0, locale).await?;
        let live = staff_invite_fixture(&db, "live@example.test", issuer, None, 0, locale).await?;
        let other = db.account().await?;
        let other_address: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
            .bind(other)
            .fetch_one(&db.pool)
            .await?;
        let attributed =
            staff_invite_fixture(&db, &other_address, issuer, None, 39, locale).await?;
        let accepted = staff_invite_fixture(
            &db,
            "previous@example.test",
            issuer,
            Some(other),
            39,
            locale,
        )
        .await?;
        oteryn_db::migrate(&db.pool).await?;

        assert_eq!(
            verify::consume(&db.pool, "bad", "termination test password").await?,
            None
        );
        assert_eq!(
            verify::consume(&db.pool, &"0".repeat(64), "termination test password").await?,
            None
        );
        assert_eq!(
            verify::consume(&db.pool, &token, "termination test password").await?,
            Some(subject)
        );
        assert_eq!(
            verify::consume(&db.pool, &token, "termination test password").await?,
            None
        );
        let state = |id| {
            sqlx::query_as::<_, (String, Option<Uuid>, Option<Uuid>, bool)>(
                "SELECT i.email,i.recipient_at_issuance,i.request_key,
                        EXISTS(SELECT FROM outbox o WHERE o.kind='email.staff-invite'
                               AND o.idempotency_key=i.id::text)
                 FROM staff_invites i WHERE i.id=$1",
            )
            .bind(id)
            .fetch_one(&db.pool)
        };
        assert_eq!(
            state(invite).await?,
            (address.into(), None, Some(request_key), true)
        );
        let terminations = service(&db, Arc::new(BoundaryFixture::default()))?;
        let closure = request(&terminations, subject).await?;
        db.due(closure.id).await?;
        assert_eq!(terminations.run_worker(10).await?.finalized, 1);
        make_disposal_due(&db, closure.id).await?;

        // This invite expired within the retention window. The closure can
        // finish independently, even when the invitation cannot be attributed.
        sqlx::query(
            "UPDATE staff_invites SET created_at=now()-interval '33 days',
                                       expires_at=now()-interval '31 days' WHERE id=$1",
        )
        .bind(invite)
        .execute(&db.pool)
        .await?;
        retention::Retention(db.pool.clone()).run(1).await?;
        assert!(
            sqlx::query_scalar::<_, bool>(
                "SELECT disposed_at IS NOT NULL AND disposal_audit_id IS NOT NULL
             FROM account_terminations WHERE id=$1",
            )
            .bind(closure.id)
            .fetch_one(&db.pool)
            .await?
        );
        assert_eq!(
            state(invite).await?,
            (address.into(), None, Some(request_key), true)
        );
        let job: Uuid = sqlx::query_scalar(
            "UPDATE outbox SET run_after='-infinity' WHERE kind='email.staff-invite'
             AND idempotency_key=$1 RETURNING id",
        )
        .bind(invite.to_string())
        .fetch_one(&db.pool)
        .await?;
        let claims = outbox::claim(&db.pool, 1, 600).await?;
        assert_eq!(claims.first().map(|claim| claim.id), Some(job));
        sqlx::query(
            "UPDATE staff_invites i
             SET created_at=now()-make_interval(days=>age.days),
                 expires_at=now()-make_interval(days=>age.days-2)
             FROM (VALUES ($1::uuid,38),($2::uuid,37)) AS age(id,days)
             WHERE i.id=age.id",
        )
        .bind(invite)
        .bind(legacy)
        .execute(&db.pool)
        .await?;

        let options = (*db.pool.connect_options())
            .clone()
            .options([("search_path", db.schema.as_str())]);
        let worker_pool = PgPool::connect_with(options.clone()).await?;
        retention::Retention(worker_pool.clone()).clean().await?;
        worker_pool.close().await;
        assert_eq!(
            state(invite).await?,
            (address.into(), None, Some(request_key), true)
        );
        let legacy_state = state(legacy).await?;
        assert!(outbox::finish(&db.pool, &claims[0], None, false).await?);

        // A restarted worker can retry from durable state after delivery is done.
        let worker_pool = PgPool::connect_with(options).await?;
        let retention = retention::Retention(worker_pool.clone());
        retention.clean().await?;
        let redacted = state(invite).await?;
        assert_eq!(
            redacted.0, "[redacted]",
            "expired invite still holds a deliverable recipient address"
        );
        assert!(!valid_bare_email(&redacted.0));
        assert_eq!(
            (redacted.1, redacted.2, redacted.3),
            (None, Some(request_key), false)
        );
        assert_eq!(legacy_state, ("[redacted]".into(), None, None, false));
        retention.clean().await?;
        assert_eq!(state(invite).await?, redacted);
        assert_staff_invites(&db, &[live, attributed, accepted], true).await?;
        worker_pool.close().await;

        let session = "a".repeat(64);
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,
                                      idle_expires_at,absolute_expires_at,sudo_until)
             VALUES($1,$2,$3,'invite export test',now()+interval '1 hour',
                    now()+interval '1 day',now()+interval '5 minutes')",
        )
        .bind(Sha256::digest(session.as_bytes()).to_vec())
        .bind(issuer)
        .bind("b".repeat(64))
        .execute(&db.pool)
        .await?;
        assert_eq!(
            export::download(&db.pool, &ExportConfig { enabled: false }, &session).await,
            Err(axum::http::StatusCode::NOT_FOUND)
        );
        let exported = export::download(&db.pool, &ExportConfig { enabled: true }, &session)
            .await
            .map_err(|status| format!("issuer export failed with {status}"))?;
        let records = exported["staff_invites"]
            .as_array()
            .ok_or("issuer export missing staff invites")?;
        assert_eq!(records.len(), 5);
        let record = records
            .iter()
            .find(|record| record["id"] == invite.to_string())
            .ok_or("issuer export missing invite history")?;
        assert_eq!(record["locale"], locale);
        assert!(record.get("email").is_none());
        db.close().await?;
    }
    Ok(())
}

/// A row and the ID-only mail job produced by the legacy staff invitation route.
async fn legacy_staff_invitation(
    db: &Database,
    issuer: AccountId,
    address: &str,
    locale: &str,
    role: &str,
    days_since_expiry: i32,
) -> TestResult<Uuid> {
    Ok(sqlx::query_scalar(
        "WITH invitation AS (
            INSERT INTO staff_invitations(inviter,email,role_id,locale,token_hash,created_at,expires_at)
            SELECT $1,$2,r.id,$3,sha256(uuidv7()::text::bytea),
                   now()-make_interval(days=>$5+1),now()-make_interval(days=>$5)
            FROM roles r WHERE r.key=$4 RETURNING id
         ), job AS (
            INSERT INTO outbox(kind,payload,idempotency_key,run_after,max_attempts)
            SELECT 'email.staff_invitation',jsonb_build_object('invitation',id),id::text,
                   '-infinity',10 FROM invitation
         )
         SELECT id FROM invitation",
    )
    .bind(issuer)
    .bind(address)
    .bind(locale)
    .bind(role)
    .bind(days_since_expiry)
    .fetch_one(&db.pool)
    .await?)
}

#[tokio::test]
async fn postgres_legacy_staff_invitation_sweep_bounds_redaction_and_retries_delivery_locks()
-> TestResult {
    use oteryn_db::outbox;

    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let issuer = db.account().await?;
    let former = "former@example.test";
    let first = legacy_staff_invitation(&db, issuer, former, "pl", "support", 42).await?;
    let second = legacy_staff_invitation(&db, issuer, former, "en", "content_editor", 40).await?;
    let third = legacy_staff_invitation(&db, issuer, former, "pl", "support", 38).await?;
    let recent = legacy_staff_invitation(&db, issuer, former, "en", "support", 34).await?;
    let live = legacy_staff_invitation(&db, issuer, former, "pl", "content_editor", -1).await?;
    sqlx::query("UPDATE staff_invitations SET revoked_at=created_at WHERE id=$1")
        .bind(second)
        .execute(&db.pool)
        .await?;
    let history = |id| {
        sqlx::query_as::<_, (String, String, Vec<u8>, bool, OffsetDateTime)>(
            "SELECT i.email,i.locale,i.token_hash,i.revoked_at IS NOT NULL,i.expires_at
             FROM staff_invitations i WHERE id=$1",
        )
        .bind(id)
        .fetch_one(&db.pool)
    };
    let before = history(second).await?;
    assert_eq!((&*before.0, &*before.1, before.3), (former, "en", true));

    // Claim only the oldest invitation's delivery job.
    sqlx::query(
        "UPDATE outbox SET run_after=now()+interval '1 day'
         WHERE kind <> 'email.staff_invitation' OR idempotency_key <> $1",
    )
    .bind(first.to_string())
    .execute(&db.pool)
    .await?;
    let claims = outbox::claim(&db.pool, 1, 600).await?;
    let claim = claims.first().ok_or("expected legacy delivery claim")?;
    assert_eq!(claim.kind, "email.staff_invitation");
    let mut writer = db.pool.begin().await?;
    sqlx::query("SELECT id FROM staff_invitations WHERE id=$1 FOR UPDATE")
        .bind(third)
        .execute(&mut *writer)
        .await?;

    let worker = retention::Retention(db.pool.clone());
    assert!(matches!(worker.run(0).await, Err(Error::InvalidInput)));
    worker.run(1).await?;
    let redacted = history(second).await?;
    assert_eq!(
        redacted,
        ("[redacted]".into(), before.1, before.2, before.3, before.4)
    );
    assert_eq!(history(first).await?.0, former);
    assert_eq!(history(third).await?.0, former);
    writer.rollback().await?;

    // A later sweep progresses past the leased row within the same bound.
    worker.run(1).await?;
    assert_eq!(history(third).await?.0, "[redacted]");
    assert_eq!(history(first).await?.0, former);
    // A worker that died with the lease leaves a deadline that has passed.
    sqlx::query("UPDATE outbox SET leased_until=clock_timestamp()-interval '1 second' WHERE id=$1")
        .bind(claim.id)
        .execute(&db.pool)
        .await?;
    worker.run(10).await?;
    assert_eq!(history(first).await?.0, "[redacted]");
    worker.run(10).await?;
    assert_eq!(history(second).await?, redacted);
    assert_eq!(history(recent).await?.0, former);
    assert_eq!(history(live).await?.0, former);
    db.close().await
}

#[tokio::test]
async fn postgres_legacy_staff_invitation_disposal_waits_for_delivery_lease() -> TestResult {
    use oteryn_db::outbox;

    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let issuer = db.account().await?;
    let subject = db.account().await?;
    let other = db.account().await?;
    let former = "former@example.test";
    let current = "current@example.test";
    let accepted = legacy_staff_invitation(&db, issuer, former, "en", "support", 32).await?;
    let reassigned =
        legacy_staff_invitation(&db, issuer, current, "pl", "content_editor", 32).await?;
    let pending = legacy_staff_invitation(&db, issuer, former, "pl", "support", 32).await?;
    let attributed = legacy_staff_invitation(&db, issuer, current, "en", "support", 32).await?;
    sqlx::query("UPDATE staff_invitations SET recipient_account_id=$2 WHERE id=$1")
        .bind(attributed)
        .bind(subject)
        .execute(&db.pool)
        .await?;

    // Reproduce the durable outputs of staff::accept on an older invitation.
    let mut tx = db.pool.begin().await?;
    sqlx::query("UPDATE staff_invitations SET accepted_at=created_at WHERE id=ANY($1)")
        .bind(vec![accepted, reassigned])
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id)
         VALUES($1,'rbac.invitation.accepted',$2,'{}','{\"status\":\"accepted\"}',uuidv7()),
               ($3,'rbac.invitation.accepted',$4,'{}','{\"status\":\"accepted\"}',uuidv7()),
               ($1,'rbac.invitation.created',$5,'null','{}',uuidv7())",
    )
    .bind(subject)
    .bind(accepted.to_string())
    .bind(other)
    .bind(reassigned.to_string())
    .bind(pending.to_string())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    sqlx::query("UPDATE accounts SET email=$2 WHERE id=$1")
        .bind(subject)
        .bind(current)
        .execute(&db.pool)
        .await?;
    let terminations = service(&db, Arc::new(BoundaryFixture::default()))?;
    let closure = request(&terminations, subject).await?;
    db.due(closure.id).await?;
    assert_eq!(terminations.run_worker(10).await?.finalized, 1);
    make_disposal_due(&db, closure.id).await?;

    sqlx::query(
        "UPDATE outbox SET run_after=now()+interval '1 day'
         WHERE kind <> 'email.staff_invitation' OR idempotency_key <> $1",
    )
    .bind(accepted.to_string())
    .execute(&db.pool)
    .await?;
    let claims = outbox::claim(&db.pool, 1, 600).await?;
    let claim = claims.first().ok_or("expected legacy delivery claim")?;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&claim.payload)?["invitation"],
        accepted.to_string()
    );

    let retention = retention::Retention(db.pool.clone());
    assert!(matches!(
        retention.run(10).await,
        Err(Error::Database(sqlx::Error::Database(error))) if error.code().as_deref() == Some("55P03")
    ));
    let disposed = || {
        sqlx::query_scalar::<_, bool>(
            "SELECT disposed_at IS NOT NULL AND disposal_audit_id IS NOT NULL
             FROM account_terminations WHERE id=$1",
        )
        .bind(closure.id)
        .fetch_one(&db.pool)
    };
    let ids = || {
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM staff_invitations ORDER BY id")
            .fetch_all(&db.pool)
    };
    let jobs = || {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT idempotency_key::uuid FROM outbox WHERE kind='email.staff_invitation'
             ORDER BY idempotency_key",
        )
        .fetch_all(&db.pool)
    };
    let mut before = vec![accepted, reassigned, pending, attributed];
    before.sort_unstable();
    assert!(!disposed().await?);
    assert_eq!(ids().await?, before);
    assert_eq!(jobs().await?, before);
    assert!(outbox::finish(&db.pool, claim, None, false).await?);
    retention.run(10).await?;
    assert!(disposed().await?);
    let mut remaining = vec![reassigned, pending];
    remaining.sort_unstable();
    assert_eq!(ids().await?, remaining);
    assert_eq!(jobs().await?, remaining);
    retention.run(10).await?;
    assert_eq!(ids().await?, remaining);
    assert_eq!(jobs().await?, remaining);
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT FROM audit_log WHERE actor=$1
             AND action='rbac.invitation.accepted' AND target=$2)",
        )
        .bind(subject)
        .bind(accepted.to_string())
        .fetch_one(&db.pool)
        .await?
    );
    db.close().await
}

/// Migrations 20261220130200 and 20261220150100 each changed the disposal
/// function; after all migrations both changes hold together.
#[tokio::test]
async fn postgres_disposal_keeps_shared_history_and_erases_legacy_invitation_jobs() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let issuer = db.account().await?;
    let subject = db.account().await?;
    let acceptor = db.account().await?;
    let previous = db.account().await?;
    let pending =
        legacy_staff_invitation(&db, issuer, "pending@example.test", "en", "support", 32).await?;
    let foreign =
        legacy_staff_invitation(&db, issuer, "foreign@example.test", "pl", "support", 32).await?;
    sqlx::query("UPDATE staff_invitations SET recipient_account_id=$2 WHERE id=ANY($1)")
        .bind(vec![pending, foreign])
        .bind(subject)
        .execute(&db.pool)
        .await?;
    // The acceptance audit names another live account, so the subject's
    // binding is not proof that the subject received the invitation.
    let mut tx = db.pool.begin().await?;
    sqlx::query("UPDATE staff_invitations SET accepted_at=created_at WHERE id=$1")
        .bind(foreign)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id)
         VALUES($1,'rbac.invitation.accepted',$2,'{}','{\"status\":\"accepted\"}',uuidv7())",
    )
    .bind(acceptor)
    .bind(foreign.to_string())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    // A reissued new referral delivered to the mailbox before and after
    // another account gave up that address keeps its shared history.
    let referral = |recipient: &'static str| {
        sqlx::query_scalar::<_, Uuid>(
            "WITH invitation AS (
                INSERT INTO referral_email_invitations(inviter_id,recipient,kind,created_at,recipient_account_id)
                VALUES($1,$2,'new',now()-interval '100 days',$3) RETURNING id
             ), attempts AS (
                INSERT INTO referral_email_attempts(invitation_id,inviter_id,created_at)
                SELECT id,$1,now()-interval '90 days' FROM invitation
                UNION ALL SELECT id,$1,now()-interval '80 days' FROM invitation
             )
             SELECT id FROM invitation",
        )
        .bind(issuer)
        .bind(recipient)
        .bind(subject)
    };
    let shared = referral("shared-mailbox@example.test")
        .fetch_one(&db.pool)
        .await?;
    let private = referral("private-mailbox@example.test")
        .fetch_one(&db.pool)
        .await?;
    sqlx::query(
        "INSERT INTO account_email_changes(account_id,kind,old_email,new_email,confirmation_hash,
             revert_hash,immediate,apply_after,expires_at,revert_until,confirmed_at,applied_at)
         VALUES($1,'primary','shared-mailbox@example.test','moved@example.test',
                sha256(convert_to('confirm','UTF8')),sha256(convert_to('revert','UTF8')),true,
                now()-interval '85 days',now()-interval '85 days',now()-interval '85 days',
                now()-interval '85 days',now()-interval '85 days')",
    )
    .bind(previous)
    .execute(&db.pool)
    .await?;

    let terminations = service(&db, Arc::new(BoundaryFixture::default()))?;
    let closure = request(&terminations, subject).await?;
    db.due(closure.id).await?;
    assert_eq!(terminations.run_worker(10).await?.finalized, 1);
    make_disposal_due(&db, closure.id).await?;
    let retention = retention::Retention(db.pool.clone());
    let mut delivery = db.pool.begin().await?;
    sqlx::query("SELECT id FROM referral_email_attempts WHERE invitation_id=$1 FOR UPDATE")
        .bind(private)
        .fetch_all(&mut *delivery)
        .await?;
    assert!(matches!(
        tokio::time::timeout(std::time::Duration::from_secs(2), retention.run(10)).await?,
        Err(Error::Database(sqlx::Error::Database(error))) if error.code().as_deref() == Some("55P03")
    ));
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT disposed_at IS NULL AND disposal_attempted_at IS NOT NULL
             FROM account_terminations WHERE id=$1",
        )
        .bind(closure.id)
        .fetch_one(&db.pool)
        .await?
    );
    delivery.commit().await?;
    retention.run(10).await?;

    let disposed: bool =
        sqlx::query_scalar("SELECT disposed_at IS NOT NULL FROM account_terminations WHERE id=$1")
            .bind(closure.id)
            .fetch_one(&db.pool)
            .await?;
    assert!(disposed);
    let invitations: Vec<(Uuid, Option<Uuid>)> =
        sqlx::query_as("SELECT id,recipient_account_id FROM staff_invitations ORDER BY id")
            .fetch_all(&db.pool)
            .await?;
    assert_eq!(invitations, [(foreign, None)]);
    let jobs: Vec<Uuid> = sqlx::query_scalar(
        "SELECT idempotency_key::uuid FROM outbox WHERE kind='email.staff_invitation'",
    )
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(jobs, [foreign]);
    let referrals: Vec<(Uuid, i64)> = sqlx::query_as(
        "SELECT i.id,(SELECT count(*) FROM referral_email_attempts a WHERE a.invitation_id=i.id)
         FROM referral_email_invitations i WHERE i.id=ANY($1) ORDER BY i.id",
    )
    .bind(vec![shared, private])
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(referrals, [(shared, 2)]);
    db.close().await
}

#[tokio::test]
async fn postgres_upgraded_staff_invite_is_redacted_at_the_disposal_deadline() -> TestResult {
    assert_legacy_staff_invite_disposal("en", false).await
}

#[tokio::test]
async fn postgres_finalized_legacy_staff_invite_can_be_attributed_before_disposal() -> TestResult {
    assert_legacy_staff_invite_disposal("pl", true).await
}

async fn assert_legacy_staff_invite_disposal(
    locale: &str,
    finalize_before_upgrade: bool,
) -> TestResult {
    use crate::export::{self, ExportConfig};
    use oteryn_db::outbox::{self, Cleanup};
    use sha2::{Digest, Sha256};

    let db = Database::new_at(Some(20261218100100))
        .await?
        .ok_or("PostgreSQL required")?;
    let subject = db.account().await?;
    let issuer = db.account().await?;
    let address: String = sqlx::query_scalar(
        "UPDATE accounts SET email_verified_at=now()-interval '32 days',locale=$2
         WHERE id=$1 RETURNING email",
    )
    .bind(subject)
    .bind(locale)
    .fetch_one(&db.pool)
    .await?;
    let invite = staff_invite_fixture(&db, &address, issuer, None, 31, locale).await?;
    let request_key = Uuid::now_v7();
    sqlx::query("UPDATE staff_invites SET request_key=$2 WHERE id=$1")
        .bind(invite)
        .bind(request_key)
        .execute(&db.pool)
        .await?;

    // Another legacy invite predates verification. A matching closure
    // digest cannot establish that the address was verified at issuance.
    let older = staff_invite_fixture(&db, &address, issuer, None, 33, locale).await?;
    let unrelated =
        staff_invite_fixture(&db, "unrelated@example.test", issuer, None, 31, locale).await?;
    let accepted = staff_invite_fixture(&db, &address, issuer, Some(issuer), 31, locale).await?;
    let after_cutoff = staff_invite_fixture(&db, &address, issuer, None, 29, locale).await?;

    let terminations = service(&db, Arc::new(BoundaryFixture::default()))?;
    let closure = request(&terminations, subject).await?;
    db.due(closure.id).await?;
    if finalize_before_upgrade {
        assert_eq!(terminations.run_worker(10).await?.finalized, 1);
    }
    oteryn_db::migrate(&db.pool).await?;
    if !finalize_before_upgrade {
        assert_eq!(terminations.run_worker(10).await?.finalized, 1);
    }
    sqlx::query(
        "UPDATE account_terminations
         SET finalized_at=statement_timestamp()-interval '720 hours'+interval '1 minute'
         WHERE id=$1",
    )
    .bind(closure.id)
    .execute(&db.pool)
    .await?;

    let options = (*db.pool.connect_options())
        .clone()
        .options([("search_path", db.schema.as_str())]);
    let pool = PgPool::connect_with(options.clone()).await?;
    let retention = retention::Retention(pool.clone());
    let completion = || {
        sqlx::query_as::<_, (bool, Option<Uuid>)>(
            "SELECT disposed_at IS NOT NULL, disposal_audit_id
             FROM account_terminations WHERE id=$1",
        )
        .bind(closure.id)
        .fetch_one(&db.pool)
    };
    retention.clean().await?;
    assert_staff_invites(
        &db,
        &[invite, older, unrelated, accepted, after_cutoff],
        true,
    )
    .await?;
    assert_eq!(completion().await?, (false, None));
    if finalize_before_upgrade {
        let attest = |ids| {
            sqlx::query_scalar::<_, i32>("SELECT platform_attribute_legacy_staff_invites($1,$2)")
                .bind(closure.id)
                .bind(ids)
                .fetch_one(&db.pool)
        };
        let Err(err) = attest(Vec::<Uuid>::new()).await else {
            return Err("legacy attribution must refuse empty evidence".into());
        };
        assert_eq!(
            err.as_database_error().and_then(|e| e.code()).as_deref(),
            Some("22023")
        );
        assert_eq!(attest(vec![unrelated, accepted, after_cutoff]).await?, 0);
        assert_eq!(attest(vec![invite]).await?, 1);
        assert_eq!(attest(vec![invite]).await?, 0);
    }
    sqlx::query(
        "UPDATE account_terminations SET finalized_at=statement_timestamp()-interval '720 hours'
         WHERE id=$1",
    )
    .bind(closure.id)
    .execute(&db.pool)
    .await?;

    let job: Uuid = sqlx::query_scalar(
        "UPDATE outbox SET run_after='-infinity' WHERE kind='email.staff-invite'
         AND idempotency_key=$1 RETURNING id",
    )
    .bind(invite.to_string())
    .fetch_one(&db.pool)
    .await?;
    let mut locked = db.pool.begin().await?;
    sqlx::query("SELECT id FROM outbox WHERE id=$1 FOR UPDATE")
        .bind(job)
        .execute(&mut *locked)
        .await?;
    retention.clean().await?;
    assert_eq!(completion().await?, (false, None));
    assert_staff_invites(&db, &[invite], true).await?;
    locked.rollback().await?;

    let claims = outbox::claim(&db.pool, 1, 600).await?;
    assert_eq!(claims.first().map(|claim| claim.id), Some(job));
    retention.clean().await?;
    assert_eq!(completion().await?, (false, None));
    assert_staff_invites(&db, &[invite], true).await?;
    pool.close().await;

    // A restarted worker retries after expiry, even if delivery never
    // acknowledges its lease. A concurrent sweep may attempt the same row.
    sqlx::query("UPDATE outbox SET leased_until=clock_timestamp() WHERE id=$1")
        .bind(job)
        .execute(&db.pool)
        .await?;
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_fixture_disposal_audit() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN RAISE EXCEPTION 'disposal audit unavailable'; END $$;
         CREATE TRIGGER refuse_fixture_disposal_audit BEFORE INSERT ON audit_log
         FOR EACH ROW WHEN (NEW.action = 'identity.account_disposed')
         EXECUTE FUNCTION refuse_fixture_disposal_audit();",
    )
    .execute(&db.pool)
    .await?;
    let pool = PgPool::connect_with(options).await?;
    let retention = retention::Retention(pool.clone());
    assert!(retention.clean().await.is_err());
    assert_eq!(completion().await?, (false, None));
    assert_staff_invites(&db, &[invite], true).await?;
    let preserved: String = sqlx::query_scalar("SELECT email FROM staff_invites WHERE id=$1")
        .bind(invite)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(preserved, address);
    sqlx::query("DROP TRIGGER refuse_fixture_disposal_audit ON audit_log")
        .execute(&db.pool)
        .await?;
    tokio::try_join!(retention.clean(), retention.clean())?;
    let completed = completion().await?;
    assert!(completed.0 && completed.1.is_some());
    let state = || {
        sqlx::query_as::<_, (String, Option<Uuid>, Option<Uuid>, bool)>(
            "SELECT email,request_key,recipient_at_issuance,
                    EXISTS(SELECT FROM outbox WHERE id=$2)
             FROM staff_invites WHERE id=$1",
        )
        .bind(invite)
        .bind(job)
        .fetch_one(&db.pool)
    };
    let erased = ("[redacted]".into(), Some(request_key), None, false);
    assert_eq!(state().await?, erased);
    assert!(!outbox::finish(&db.pool, &claims[0], None, false).await?);
    retention.clean().await?;
    assert_eq!(state().await?, erased);
    assert_eq!(completion().await?, completed);
    assert_staff_invites(&db, &[older, unrelated, accepted, after_cutoff], true).await?;
    pool.close().await;

    let session = "a".repeat(64);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,
                                  idle_expires_at,absolute_expires_at,sudo_until)
         VALUES($1,$2,$3,'invite export test',now()+interval '1 hour',
                now()+interval '1 day',now()+interval '5 minutes')",
    )
    .bind(Sha256::digest(session.as_bytes()).to_vec())
    .bind(issuer)
    .bind("b".repeat(64))
    .execute(&db.pool)
    .await?;
    assert_eq!(
        export::download(&db.pool, &ExportConfig { enabled: false }, &session).await,
        Err(axum::http::StatusCode::NOT_FOUND)
    );
    let exported = export::download(&db.pool, &ExportConfig { enabled: true }, &session)
        .await
        .map_err(|status| format!("issuer export failed with {status}"))?;
    let record = exported["staff_invites"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["id"] == invite.to_string()))
        .ok_or("issuer export missing redacted invite")?;
    assert_eq!(record["locale"], locale);
    assert!(record.get("email").is_none());
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn postgres_recovered_staff_invite_keeps_the_expiry_backstop() -> TestResult {
    use oteryn_db::outbox::Cleanup;

    let db = Database::new_at(Some(20261218100100))
        .await?
        .ok_or("PostgreSQL required")?;
    let recipient = db.account().await?;
    let issuer = db.account().await?;
    let address: String = sqlx::query_scalar(
        "UPDATE accounts SET email_verified_at=now()-interval '40 days' WHERE id=$1 RETURNING email",
    )
    .bind(recipient)
    .fetch_one(&db.pool)
    .await?;
    let invite = staff_invite_for_disposal(&db, &address, issuer, None, 36).await?;
    oteryn_db::migrate(&db.pool).await?;

    let state = || {
        sqlx::query_as::<_, (String, Option<Uuid>, bool)>(
            "SELECT i.email,i.recipient_at_issuance,
                    EXISTS(SELECT FROM outbox o WHERE o.kind='email.staff-invite'
                           AND o.idempotency_key=i.id::text)
             FROM staff_invites i WHERE i.id=$1",
        )
        .bind(invite)
        .fetch_one(&db.pool)
    };
    let retention = retention::Retention(db.pool.clone());
    retention.clean().await?;
    assert_eq!(state().await?, (address, Some(recipient), true));
    sqlx::query(
        "UPDATE staff_invites
         SET expires_at=statement_timestamp()-interval '840 hours' WHERE id=$1",
    )
    .bind(invite)
    .execute(&db.pool)
    .await?;
    retention.clean().await?;
    assert_eq!(state().await?, ("[redacted]".into(), None, false));
    db.close().await
}

#[tokio::test]
async fn postgres_legacy_staff_invite_erasure_preserves_redacted_request_key() -> TestResult {
    use oteryn_db::outbox::Cleanup;

    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let subject = db.account().await?;
    let issuer = db.account().await?;
    let expired = staff_invite_for_disposal(&db, "legacy@example.test", issuer, None, 38).await?;
    let verified = staff_invite_for_disposal(&db, "older@example.test", issuer, None, 32).await?;
    let keys = [Uuid::now_v7(), Uuid::now_v7()];
    for (invite, key) in [(expired, keys[0]), (verified, keys[1])] {
        sqlx::query("UPDATE staff_invites SET request_key=$2 WHERE id=$1")
            .bind(invite)
            .bind(key)
            .execute(&db.pool)
            .await?;
    }
    let service = service(&db, Arc::new(BoundaryFixture::default()))?;
    let closure = request(&service, subject).await?;
    db.due(closure.id).await?;
    assert_eq!(service.run_worker(10).await?.finalized, 1);
    make_disposal_due(&db, closure.id).await?;
    retention::Retention(db.pool.clone()).clean().await?;

    let preserved_key = |invite| {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT request_key FROM staff_invites WHERE id=$1 AND email='[redacted]'",
        )
        .bind(invite)
        .fetch_one(&db.pool)
    };
    let erase = |invite| {
        sqlx::query_scalar::<_, bool>("SELECT platform_erase_legacy_staff_invites($1,$2)")
            .bind(closure.id)
            .bind([invite])
            .fetch_one(&db.pool)
    };
    assert_eq!(preserved_key(expired).await?, keys[0]);
    assert!(!erase(expired).await?);
    assert!(erase(verified).await?);
    assert!(!erase(verified).await?);
    assert_eq!(preserved_key(expired).await?, keys[0]);
    assert_eq!(preserved_key(verified).await?, keys[1]);
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT FROM outbox WHERE kind='email.staff-invite'
                           AND idempotency_key=ANY($1::uuid[]::text[]))",
        )
        .bind([expired, verified])
        .fetch_one(&db.pool)
        .await?
    );
    db.close().await
}

#[tokio::test]
async fn postgres_due_worker_runs_due_work_when_reconciliation_fails() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let boundary = Arc::new(BoundaryFixture {
        fail_reconcile: true,
        ..BoundaryFixture::default()
    });
    let worker = service(&db, boundary)?;
    let account = db.account().await?;
    let pending = request(&worker, account).await?;
    db.due(pending.id).await?;
    assert_eq!(
        worker.run_worker(1).await?,
        WorkerResult {
            finalized: 1,
            blocked: 0
        }
    );
    let finalized: bool =
        sqlx::query_scalar("SELECT finalized_at IS NOT NULL FROM account_terminations WHERE id=$1")
            .bind(pending.id)
            .fetch_one(&db.pool)
            .await?;
    assert!(finalized);
    db.close().await
}

#[test]
fn closure_receipt_language_deadline_and_reference() -> TestResult {
    let mut receipt = receipts::Receipt {
        termination_id: Uuid::now_v7(),
        kind: "requested".into(),
        scheduled_for: OffsetDateTime::from_unix_timestamp(14 * 86400)?,
        created_at: OffsetDateTime::UNIX_EPOCH,
    };
    for (lang, scheduled, cancelled, finished) in [
        ("en", "We scheduled", "We cancelled", "We closed"),
        ("pl", "Zaplanowaliśmy", "Anulowaliśmy", "Zamknęliśmy"),
    ] {
        for (kind, title) in [
            ("requested", scheduled),
            ("cancelled", cancelled),
            ("finalized", finished),
        ] {
            receipt.kind = kind.into();
            let body = receipt.message(lang)?;
            assert!(body.starts_with(title));
            assert!(body.contains(&receipt.termination_id.to_string()));
            assert_eq!(body.contains("1970-01-15 00:00 UTC"), kind == "requested");
        }
    }
    receipt.kind = "other".into();
    assert!(matches!(receipt.message("en"), Err(Error::InvalidInput)));
    Ok(())
}

#[tokio::test]
async fn postgres_closure_receipts_follow_commits_and_disposal() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let account = db.account().await?;
    let other = db.account().await?;
    let original: String =
        sqlx::query_scalar("UPDATE accounts SET mail_locale='pl' WHERE id=$1 RETURNING email")
            .bind(account)
            .fetch_one(&db.pool)
            .await?;
    sqlx::query(
        "INSERT INTO editorial_media_upload_receipts(account_id,upload_key,fingerprint)
        SELECT id,uuidv7(),sha256(id::text::bytea) FROM accounts WHERE id IN ($1,$2)",
    )
    .bind(account)
    .bind(other)
    .execute(&db.pool)
    .await?;
    let service = service(&db, Arc::new(BoundaryFixture::default()))?;
    let proof = ActorProof(account.to_string());
    assert!(matches!(
        service.request(account, &proof, "wrong", "TERMINATE").await,
        Err(Error::Unauthorized)
    ));
    let first = request(&service, account).await?;
    assert_eq!(request(&service, account).await?.id, first.id);
    service
        .cancel(account, &proof, "termination test password")
        .await?;
    assert!(matches!(
        service
            .cancel(account, &proof, "termination test password")
            .await,
        Err(Error::NoPending)
    ));
    let last = request(&service, account).await?;
    db.due(last.id).await?;
    assert!(service.finalize(account).await?);
    assert!(!service.finalize(account).await?);
    let capture = oteryn_notify::CaptureSender::default();
    let send = || receipts::dispatch(&db.pool, &capture, "https://portal.example.test");
    tokio::try_join!(send(), send())?;
    send().await?;
    let emails = capture.emails.lock().map_err(|_| "mail capture")?.clone();
    assert_eq!(emails.len(), 4);
    let mut kinds = Vec::new();
    for email in emails {
        assert_eq!(email.recipient, original);
        let (_, code) = email
            .text
            .rsplit_once("/pl/closure-receipt?code=")
            .ok_or("receipt link")?;
        let receipt = receipts::read(&db.pool, code).await?.ok_or("receipt")?;
        assert!(receipt.message("pl")?.starts_with(&email.subject));
        assert!(email.text.contains(&receipt.termination_id.to_string()));
        assert!(email.html.contains(code));
        sqlx::query("UPDATE email_outbox SET delivered_at=now()-interval '31 days' WHERE id=$1")
            .bind(email.id)
            .execute(&db.pool)
            .await?;
        assert!(receipts::read(&db.pool, code).await?.is_none());
        kinds.push(receipt.kind);
    }
    kinds.sort();
    assert_eq!(kinds, ["cancelled", "finalized", "requested", "requested"]);
    assert!(matches!(
        receipts::read(&db.pool, "bad").await,
        Err(Error::InvalidInput)
    ));
    assert!(receipts::read(&db.pool, &"0".repeat(64)).await?.is_none());
    make_disposal_due(&db, last.id).await?;
    let retention = retention::Retention(db.pool.clone());
    tokio::try_join!(retention.run(10), retention.run(10))?;
    let remaining: Vec<Uuid> =
        sqlx::query_scalar("SELECT account_id FROM editorial_media_upload_receipts")
            .fetch_all(&db.pool)
            .await?;
    assert_eq!(remaining, [other]);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM email_outbox WHERE account_id=$1")
        .bind(account)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 0);
    db.close().await
}

#[derive(Debug, Default)]
struct RefusingSender(std::sync::atomic::AtomicUsize);
impl oteryn_notify::EmailSender for RefusingSender {
    fn send<'a>(&'a self, _: &'a oteryn_notify::Email) -> oteryn_notify::NotifyFuture<'a, ()> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async { Err("refused address".into()) })
    }
}

#[derive(Debug, Default)]
struct StalledSender(std::sync::Mutex<Vec<String>>);
impl oteryn_notify::EmailSender for StalledSender {
    fn send<'a>(&'a self, email: &'a oteryn_notify::Email) -> oteryn_notify::NotifyFuture<'a, ()> {
        Box::pin(async {
            self.0
                .lock()
                .map_err(|_| "mail capture")?
                .push(email.text.clone());
            std::future::pending().await
        })
    }
}

#[tokio::test]
async fn postgres_refused_closure_mail_waits_and_is_given_up() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let account = db.account().await?;
    let service = service(&db, Arc::new(BoundaryFixture::default()))?;
    request(&service, account).await?;
    let refusing = RefusingSender::default();
    let attempts = || refusing.0.load(std::sync::atomic::Ordering::SeqCst);
    let send = || receipts::dispatch(&db.pool, &refusing, "https://portal.example.test");
    assert!(send().await.is_err());
    // The address rests, so the shared cleanup job succeeds again.
    send().await?;
    assert_eq!(attempts(), 1);
    sqlx::query("UPDATE email_outbox SET created_at=created_at-interval '2 hours',updated_at=now()-interval '61 minutes'")
        .execute(&db.pool)
        .await?;
    assert!(send().await.is_err());
    assert_eq!(attempts(), 2);
    sqlx::query("UPDATE email_outbox SET created_at=now()-interval '8 days',updated_at=now()-interval '2 hours'")
        .execute(&db.pool)
        .await?;
    send().await?;
    assert_eq!(attempts(), 2);
    // The wait doubles after every attempt.
    sqlx::query("UPDATE email_outbox SET created_at=now()-interval '3 hours',updated_at=now()-interval '119 minutes'")
        .execute(&db.pool)
        .await?;
    send().await?;
    assert_eq!(attempts(), 2);
    sqlx::query("UPDATE email_outbox SET updated_at=now()-interval '121 minutes'")
        .execute(&db.pool)
        .await?;
    let sender = StalledSender::default();
    let stalled = receipts::dispatch(&db.pool, &sender, "https://portal.example.test");
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(20), stalled)
            .await?
            .is_err()
    );
    // The mail server may still deliver that mail, and a later attempt succeeds.
    sqlx::query("UPDATE email_outbox SET updated_at=now()-interval '5 hours'")
        .execute(&db.pool)
        .await?;
    let capture = oteryn_notify::CaptureSender::default();
    receipts::dispatch(&db.pool, &capture, "https://portal.example.test").await?;
    let mut texts = sender.0.lock().map_err(|_| "mail capture")?.clone();
    texts.extend(
        capture
            .emails
            .lock()
            .map_err(|_| "mail capture")?
            .iter()
            .map(|email| email.text.clone()),
    );
    assert_eq!(texts.len(), 2);
    for text in texts {
        let (_, code) = text.rsplit_once("?code=").ok_or("receipt link")?;
        assert!(receipts::read(&db.pool, code).await?.is_some());
    }
    let recorded: bool = sqlx::query_scalar(
        "SELECT delivered_at IS NOT NULL AND cardinality(closure_receipt_hashes)=4 FROM email_outbox",
    )
    .fetch_one(&db.pool)
    .await?;
    assert!(recorded);
    db.close().await
}
