use super::*;
use sqlx::{PgPool, postgres::PgPoolOptions};
use time::Duration;
type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

// Synthetic source authority proves test facts only; never mounted in production.
#[derive(Debug)]
struct Trusted;
impl Authority for Trusted {
    async fn account(&self, tx: &mut Transaction<'_, Postgres>, account: Uuid) -> Result<()> {
        let active: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM accounts WHERE id=$1 AND status='active')",
        )
        .bind(account)
        .fetch_one(&mut **tx)
        .await?;
        if active { Ok(()) } else { Err(Error::Denied) }
    }
    async fn account_snapshot(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
    ) -> Result<()> {
        self.account(tx, account).await
    }
    async fn publish(&self, _: &mut Transaction<'_, Postgres>, _: Uuid) -> Result<()> {
        Ok(())
    }
    async fn event(&self, _: &mut Transaction<'_, Postgres>, event: &Event) -> Result<()> {
        if event.metric == "synthetic" {
            Ok(())
        } else {
            Err(Error::Denied)
        }
    }
}
#[derive(Debug)]
struct Wire;
impl Rewards for Wire {
    fn delivers(&self, _: RewardKind) -> bool {
        true
    }
    async fn enqueue(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
        _: Uuid,
        operation: Uuid,
        reward: &Reward,
    ) -> Result<Uuid> {
        let delivery = Uuid::now_v7();
        sqlx::query("INSERT INTO synthetic_deliveries (id,operation_id,account_id,grant_key) VALUES ($1,$2,$3,$4)")
            .bind(delivery)
            .bind(operation)
            .bind(account)
            .bind(&reward.grant_key)
            .execute(&mut **tx)
            .await?;
        Ok(delivery)
    }
}
#[derive(Debug)]
struct Coins;
impl Payment for Coins {
    async fn debit(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
        operation: Uuid,
        amount: i64,
    ) -> Result<()> {
        let n = sqlx::query(
            "UPDATE synthetic_wallet SET balance=balance-$2 WHERE account_id=$1 AND balance>=$2",
        )
        .bind(account)
        .bind(amount)
        .execute(&mut **tx)
        .await?
        .rows_affected();
        if n != 1 {
            return Err(Error::Denied);
        }
        sqlx::query("INSERT INTO synthetic_debits VALUES ($1)")
            .bind(operation)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }
}
fn season(now: OffsetDateTime) -> Season {
    Season {
        id: Uuid::now_v7(),
        starts_at: now + Duration::hours(1),
        ends_at: now + Duration::hours(1) + Duration::days(42),
        price: 100,
        challenges: vec![
            Challenge {
                id: Uuid::now_v7(),
                source: Source::Journal,
                metric: "synthetic".into(),
                target: 2,
                xp: 10,
            },
            Challenge {
                id: Uuid::now_v7(),
                source: Source::Portal,
                metric: "synthetic".into(),
                target: 1,
                xp: 5,
            },
        ],
        rewards: vec![
            Reward {
                id: Uuid::now_v7(),
                paid: false,
                xp: 10,
                kind: RewardKind::Cosmetic,
                grant_key: "synthetic.frame".into(),
                grant_revision: "1".into(),
                premium_days: None,
            },
            Reward {
                id: Uuid::now_v7(),
                paid: true,
                xp: 15,
                kind: RewardKind::Cosmetic,
                grant_key: "synthetic.title".into(),
                grant_revision: "1".into(),
                premium_days: None,
            },
        ],
    }
}
pub(super) struct Db {
    admin: PgPool,
    pub(super) pool: PgPool,
    schema: String,
    pub(super) account: Uuid,
    season: Season,
}
impl Db {
    async fn new() -> std::result::Result<Option<Self>, Box<dyn std::error::Error>> {
        let url = match std::env::var("PORTAL_TEST_DATABASE_URL") {
            Ok(url) => url,
            Err(std::env::VarError::NotPresent) => {
                eprintln!("SKIPPED PostgreSQL season pass test: PORTAL_TEST_DATABASE_URL is unset");
                return Ok(None);
            }
            Err(e) => return Err(e.into()),
        };
        Self::connect(&url).await.map(Some)
    }
    pub(super) async fn required() -> std::result::Result<Self, Box<dyn std::error::Error>> {
        let url = std::env::var("PORTAL_TEST_DATABASE_URL").map_err(|e| {
            format!(
                "PORTAL_TEST_DATABASE_URL is required for this PostgreSQL season pass test: {e}"
            )
        })?;
        Self::connect(&url).await
    }
    async fn connect(url: &str) -> std::result::Result<Self, Box<dyn std::error::Error>> {
        let admin = PgPoolOptions::new().max_connections(1).connect(url).await?;
        let schema = format!("pass_test_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let path = schema.clone();
        let pool = PgPoolOptions::new()
            .max_connections(4)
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
            .await?;
        oteryn_db::migrate(&pool).await?;
        sqlx::raw_sql("CREATE TABLE synthetic_wallet(account_id uuid PRIMARY KEY,balance bigint NOT NULL CHECK(balance>=0)); CREATE TABLE synthetic_debits(id uuid PRIMARY KEY); CREATE TABLE synthetic_deliveries(id uuid PRIMARY KEY,operation_id uuid NOT NULL UNIQUE,account_id uuid,grant_key text);").execute(&pool).await?;
        let account = Uuid::now_v7();
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale) VALUES($1,'pass@example.invalid','unused','active',now(),'en')").bind(account).execute(&pool).await?;
        sqlx::query("INSERT INTO synthetic_wallet VALUES($1,200)")
            .bind(account)
            .execute(&pool)
            .await?;
        let now = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&pool)
            .await?;
        let season = season(now);
        let db = Self {
            admin,
            pool,
            schema,
            account,
            season,
        };
        db.service().publish(db.account, &db.season).await?;
        let mut tx = db.edit_published().await?;
        sqlx::query("UPDATE pass_seasons SET starts_at=starts_at-interval '2 hours',ends_at=ends_at-interval '2 hours'").execute(&mut *tx).await?;
        db.commit_published(tx).await?;
        Ok(db)
    }
    /// A published season never changes, so only a fixture moves it in time or
    /// swaps its parts. The guards are off in this transaction alone.
    async fn edit_published(
        &self,
    ) -> std::result::Result<Transaction<'static, Postgres>, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::raw_sql(
            "ALTER TABLE pass_seasons DISABLE TRIGGER pass_seasons_immutable;
             ALTER TABLE pass_challenges DISABLE TRIGGER pass_challenges_immutable;
             ALTER TABLE pass_rewards DISABLE TRIGGER pass_rewards_immutable;",
        )
        .execute(&mut *tx)
        .await?;
        Ok(tx)
    }
    async fn commit_published(
        &self,
        mut tx: Transaction<'static, Postgres>,
    ) -> std::result::Result<(), sqlx::Error> {
        sqlx::raw_sql(
            "ALTER TABLE pass_seasons ENABLE TRIGGER pass_seasons_immutable;
             ALTER TABLE pass_challenges ENABLE TRIGGER pass_challenges_immutable;
             ALTER TABLE pass_rewards ENABLE TRIGGER pass_rewards_immutable;",
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await
    }
    fn service(&self) -> Passes<Trusted, Coins, Wire> {
        Passes::new(
            self.pool.clone(),
            Flags {
                enabled: true,
                paid: true,
                rewards: true,
            },
            Trusted,
            Coins,
            Wire,
        )
    }
    fn event(&self, index: usize) -> Event {
        let c = &self.season.challenges[index];
        Event {
            id: Uuid::now_v7(),
            account: self.account,
            season: self.season.id,
            challenge: c.id,
            source: c.source,
            metric: c.metric.clone(),
            amount: c.target,
            occurred_at: OffsetDateTime::now_utc() - Duration::seconds(1),
        }
    }
    pub(super) async fn close(self) -> TestResult {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
        self.admin.close().await;
        Ok(())
    }
}
#[test]
fn definitions_reject_invalid_duration_unknown_keys_and_overflow() {
    let mut s = season(OffsetDateTime::now_utc());
    assert!(s.validate().is_ok());
    s.ends_at += Duration::days(15);
    assert!(matches!(s.validate(), Err(Error::Invalid)));
    s.ends_at -= Duration::days(15);
    s.rewards[0].grant_key = "../bad".into();
    assert!(s.validate().is_err());
    s.rewards[0].grant_key = "frame".into();
    s.challenges[0].xp = i64::MAX;
    assert!(s.validate().is_err());
    assert!(!valid_id(Uuid::nil()));
    assert!(key("1.frame"));
    assert!(wire_revision("18446744073709551615"));
    for invalid in ["v1", "0", "01", "18446744073709551616"] {
        assert!(!wire_revision(invalid));
    }
}
#[tokio::test]
async fn postgres_verified_sources_replay_and_payload_conflict() -> TestResult {
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let service = db.service();
    let event = db.event(0);
    assert_eq!(service.record(&event).await?.xp, 10);
    assert_eq!(service.record(&event).await?.xp, 10);
    let mut altered = event.clone();
    altered.amount = 1;
    assert!(matches!(
        service.record(&altered).await,
        Err(Error::Conflict)
    ));
    assert_eq!(service.record(&db.event(1)).await?.xp, 15);
    assert_eq!(service.record(&db.event(0)).await?.xp, 15);
    db.close().await
}
#[tokio::test]
async fn postgres_bad_input_unknown_authority_and_time_deny() -> TestResult {
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let service = db.service();
    let mut event = db.event(0);
    event.amount = 0;
    assert!(matches!(service.record(&event).await, Err(Error::Invalid)));
    event = db.event(0);
    event.source = Source::Portal;
    assert!(matches!(service.record(&event).await, Err(Error::Denied)));
    event = db.event(0);
    event.occurred_at += Duration::days(1);
    assert!(matches!(service.record(&event).await, Err(Error::Denied)));
    event = db.event(0);
    event.occurred_at -= Duration::days(2);
    assert!(matches!(service.record(&event).await, Err(Error::Denied)));
    let unavailable = Passes::new(
        db.pool.clone(),
        Flags {
            enabled: true,
            paid: true,
            rewards: true,
        },
        Unavailable,
        Coins,
        Wire,
    );
    assert!(matches!(
        unavailable.record(&db.event(0)).await,
        Err(Error::Unavailable)
    ));
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(db.account)
        .execute(&db.pool)
        .await?;
    assert!(matches!(
        service.progress(db.account, db.season.id).await,
        Err(Error::Denied)
    ));
    db.close().await
}
#[tokio::test]
async fn postgres_purchase_concurrency_and_insufficient_funds() -> TestResult {
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let service = db.service();
    let operation = Uuid::now_v7();
    let (a, b) = tokio::join!(
        service.buy(db.account, db.season.id, operation),
        service.buy(db.account, db.season.id, operation)
    );
    assert!(a?.paid && b?.paid);
    let balance: i64 = sqlx::query_scalar("SELECT balance FROM synthetic_wallet")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(balance, 100);
    assert!(matches!(
        service.buy(db.account, db.season.id, Uuid::now_v7()).await,
        Err(Error::Conflict)
    ));
    sqlx::query("UPDATE pass_progress SET paid=false,purchase_key=NULL")
        .execute(&db.pool)
        .await?;
    sqlx::query("UPDATE synthetic_wallet SET balance=0")
        .execute(&db.pool)
        .await?;
    assert!(matches!(
        service.buy(db.account, db.season.id, Uuid::now_v7()).await,
        Err(Error::Denied)
    ));
    assert!(!service.progress(db.account, db.season.id).await?.paid);
    db.close().await
}
#[tokio::test]
async fn postgres_claim_eligibility_replay_and_atomic_wire_failure() -> TestResult {
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let service = db.service();
    let reward = db.season.rewards[0].id;
    let op = Uuid::now_v7();
    assert!(matches!(
        service.claim(db.account, db.season.id, reward, op).await,
        Err(Error::Denied)
    ));
    service.record(&db.event(0)).await?;
    let blocked = Passes::new(
        db.pool.clone(),
        Flags {
            enabled: true,
            paid: true,
            rewards: true,
        },
        Trusted,
        Coins,
        Unavailable,
    );
    assert!(matches!(
        blocked.claim(db.account, db.season.id, reward, op).await,
        Err(Error::Unavailable)
    ));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM pass_claims")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 0);
    let competing_op = Uuid::now_v7();
    let (a, b) = tokio::join!(
        service.claim(db.account, db.season.id, reward, op),
        service.claim(db.account, db.season.id, reward, competing_op)
    );
    let claimed = match (a, b) {
        (Ok(claim), Err(Error::Conflict)) | (Err(Error::Conflict), Ok(claim)) => claim,
        result => {
            return Err(format!("expected one claim and one conflict, got {result:?}").into());
        }
    };
    assert_eq!(
        service
            .claim(db.account, db.season.id, reward, claimed.operation)
            .await?,
        claimed
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM synthetic_deliveries")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 1);
    service.record(&db.event(1)).await?;
    assert!(matches!(
        service
            .claim(
                db.account,
                db.season.id,
                db.season.rewards[1].id,
                Uuid::now_v7()
            )
            .await,
        Err(Error::Denied)
    ));
    service
        .buy(db.account, db.season.id, Uuid::now_v7())
        .await?;
    let paid_reward = db.season.rewards[1].id;
    assert!(matches!(
        service
            .claim(db.account, db.season.id, reward, Uuid::now_v7())
            .await,
        Err(Error::Conflict)
    ));
    assert!(matches!(
        service
            .claim(db.account, db.season.id, paid_reward, claimed.operation)
            .await,
        Err(Error::Conflict)
    ));
    assert!(matches!(
        service
            .claim(db.account, Uuid::now_v7(), reward, claimed.operation)
            .await,
        Err(Error::Conflict)
    ));
    let op = Uuid::now_v7();
    let (a, b) = tokio::join!(
        service.claim(db.account, db.season.id, paid_reward, op),
        service.claim(db.account, db.season.id, paid_reward, op)
    );
    let delivery: Uuid =
        sqlx::query_scalar("SELECT id FROM synthetic_deliveries WHERE operation_id=$1")
            .bind(op)
            .fetch_one(&db.pool)
            .await?;
    assert_ne!(delivery, op);
    let expected = Claim {
        operation: op,
        delivery,
    };
    assert_eq!(a?, expected);
    assert_eq!(b?, expected);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM synthetic_deliveries")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 2);
    db.close().await
}
#[tokio::test]
async fn postgres_claim_operation_serializes_across_accounts() -> TestResult {
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let other = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale) VALUES($1,'other-claim@example.invalid','unused','active',now(),'en')")
        .bind(other)
        .execute(&db.pool)
        .await?;
    let service = db.service();
    service.record(&db.event(0)).await?;
    service
        .record(&Event {
            account: other,
            ..db.event(0)
        })
        .await?;
    let reward = db.season.rewards[0].id;
    let op = Uuid::now_v7();
    let (first, second) = tokio::join!(
        service.claim(db.account, db.season.id, reward, op),
        service.claim(other, db.season.id, reward, op)
    );
    let (winner, receipt) = match (first, second) {
        (Ok(receipt), Err(Error::Conflict)) => (db.account, receipt),
        (Err(Error::Conflict), Ok(receipt)) => (other, receipt),
        result => {
            return Err(format!("expected one claim and one conflict, got {result:?}").into());
        }
    };
    assert_eq!(
        service.claim(winner, db.season.id, reward, op).await?,
        receipt
    );
    let deliveries: Vec<Uuid> = sqlx::query_scalar("SELECT account_id FROM synthetic_deliveries")
        .fetch_all(&db.pool)
        .await?;
    assert_eq!(deliveries, [winner]);
    db.close().await
}
#[tokio::test]
async fn postgres_disabled_flags_and_ended_season_deny() -> TestResult {
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let disabled = Passes::new(db.pool.clone(), Flags::default(), Trusted, Coins, Wire);
    assert!(matches!(
        disabled.record(&db.event(0)).await,
        Err(Error::Disabled)
    ));
    let free = Passes::new(
        db.pool.clone(),
        Flags {
            enabled: true,
            ..Flags::default()
        },
        Trusted,
        Coins,
        Wire,
    );
    assert!(matches!(
        free.buy(db.account, db.season.id, Uuid::now_v7()).await,
        Err(Error::Disabled)
    ));
    assert!(matches!(
        free.claim(
            db.account,
            db.season.id,
            db.season.rewards[0].id,
            Uuid::now_v7()
        )
        .await,
        Err(Error::Disabled)
    ));
    let mut tx = db.edit_published().await?;
    sqlx::query("UPDATE pass_seasons SET starts_at=starts_at-interval '60 days',ends_at=ends_at-interval '60 days'").execute(&mut *tx).await?;
    db.commit_published(tx).await?;
    assert!(matches!(
        db.service().record(&db.event(0)).await,
        Err(Error::Denied)
    ));
    db.close().await
}

#[derive(Debug, Clone, Copy)]
struct WalletAuthority;
impl oteryn_wallet::AccountStateReader for WalletAuthority {
    async fn state(&self, _: &mut sqlx::PgConnection, _: Uuid) -> oteryn_wallet::AccountState {
        oteryn_wallet::AccountState::Active
    }
}
impl oteryn_wallet::TransferBlockCheck for WalletAuthority {
    async fn permission(
        &self,
        _: &mut sqlx::PgConnection,
        _: Uuid,
    ) -> oteryn_wallet::TransferPermission {
        oteryn_wallet::TransferPermission::Allowed
    }
}
impl oteryn_wallet::AuditHook for WalletAuthority {
    async fn adjustment(
        &self,
        _: &mut sqlx::PgConnection,
        _: &oteryn_wallet::AdjustmentAudit,
    ) -> bool {
        true
    }
}
#[tokio::test]
async fn postgres_real_wallet_debit_replay_and_disabled_wallet() -> TestResult {
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let ledger = oteryn_wallet::Ledger::new(
        db.pool.clone(),
        oteryn_wallet::WalletFlags { enabled: true },
        WalletAuthority,
        WalletAuthority,
        WalletAuthority,
    );
    ledger
        .adjust(
            Uuid::now_v7(),
            db.account,
            200,
            db.account,
            "synthetic test credit",
        )
        .await?;
    let payment = Wallet::new(ledger.clone());
    let service = Passes::new(
        db.pool.clone(),
        Flags {
            enabled: true,
            paid: true,
            rewards: true,
        },
        Trusted,
        payment,
        Wire,
    );
    let operation = Uuid::now_v7();
    service.buy(db.account, db.season.id, operation).await?;
    service.buy(db.account, db.season.id, operation).await?;
    assert_eq!(ledger.balance(db.account).await?.available, 100);
    sqlx::query("UPDATE pass_progress SET paid=false,purchase_key=NULL")
        .execute(&db.pool)
        .await?;
    let disabled = oteryn_wallet::Ledger::new(
        db.pool.clone(),
        oteryn_wallet::WalletFlags::default(),
        WalletAuthority,
        WalletAuthority,
        WalletAuthority,
    );
    let blocked = Passes::new(
        db.pool.clone(),
        Flags {
            enabled: true,
            paid: true,
            rewards: true,
        },
        Trusted,
        Wallet::new(disabled),
        Wire,
    );
    assert!(matches!(
        blocked.buy(db.account, db.season.id, Uuid::now_v7()).await,
        Err(Error::Denied)
    ));
    assert!(!blocked.progress(db.account, db.season.id).await?.paid);
    db.close().await
}

#[tokio::test]
async fn postgres_browser_session_csrf_purchase_and_claim() -> TestResult {
    use axum::{
        Extension, Router,
        body::{Body, to_bytes},
        extract::State,
        http::{Request, StatusCode, header},
        routing::get,
    };
    use oteryn_web::{
        csrf::CsrfConfig,
        session::{self, BrowserSession, PrivilegeChange, SessionLayer},
    };
    use tower::ServiceExt;
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    async fn login(
        State(account): State<Uuid>,
        Extension(session): Extension<BrowserSession>,
    ) -> std::result::Result<String, StatusCode> {
        session::rotate(&session, PrivilegeChange::AuthorizedLogin(account, 1))
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        session
            .csrf_token()
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
    }
    let login = Router::new()
        .route("/test-login", get(login))
        .layer(axum::middleware::from_fn_with_state(
            SessionLayer::new(db.pool.clone()),
            session::middleware,
        ))
        .with_state(db.account);
    let response = login
        .oneshot(Request::get("/test-login").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .ok_or("missing session cookie")?
        .to_owned();
    let csrf = String::from_utf8(to_bytes(response.into_body(), 4096).await?.to_vec())?;
    let ledger = oteryn_wallet::Ledger::new(
        db.pool.clone(),
        oteryn_wallet::WalletFlags { enabled: true },
        WalletAuthority,
        WalletAuthority,
        WalletAuthority,
    );
    ledger
        .adjust(
            Uuid::now_v7(),
            db.account,
            200,
            db.account,
            "Synthetic pass fixture",
        )
        .await?;
    let service = Passes::new(
        db.pool.clone(),
        Flags {
            enabled: true,
            paid: true,
            rewards: true,
        },
        Trusted,
        Wallet::new(ledger.clone()),
        Wire,
    );
    let router = web::router(
        db.pool.clone(),
        service,
        Flags {
            enabled: true,
            paid: true,
            rewards: true,
        },
        CsrfConfig {
            trusted_origins: vec!["https://portal.example.invalid".into()],
            ..CsrfConfig::default()
        },
    );
    let timestamps = || {
        sqlx::query_as::<_, (OffsetDateTime, OffsetDateTime, OffsetDateTime, OffsetDateTime)>(
            "SELECT last_seen_at,updated_at,idle_expires_at,absolute_expires_at FROM web_sessions WHERE account_id=$1",
        )
        .bind(db.account)
        .fetch_one(&db.pool)
    };
    let before = timestamps().await?;
    let response = router
        .clone()
        .oneshot(
            Request::get("/en/pass")
                .header(header::COOKIE, &cookie)
                .header("sec-fetch-site", "cross-site")
                .header("sec-fetch-mode", "navigate")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "private, no-store"
    );
    assert!(!response.headers().contains_key(header::SET_COOKIE));
    assert_eq!(timestamps().await?, before);
    let html = String::from_utf8(to_bytes(response.into_body(), 64000).await?.to_vec())?;
    assert!(html.contains("Game journal challenge"));
    assert!(html.contains("Portal challenge"));
    assert!(html.contains("Buy paid track"));
    assert_eq!(
        db.service().progress(db.account, db.season.id).await?,
        Progress { xp: 0, paid: false }
    );
    let rows: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM pass_progress), (SELECT count(*) FROM pass_challenge_progress),
                (SELECT count(*) FROM pass_events), (SELECT count(*) FROM pass_claims)",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(rows, (0, 0, 0, 0));
    let operation = Uuid::now_v7();
    let uri = format!("/en/pass/{}/buy", db.season.id);
    let mut blocker = db.pool.begin().await?;
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('season-pass-buy:' || $1::uuid::text, 0))",
    )
    .bind(operation)
    .execute(&mut *blocker)
    .await?;
    for (lang, notice, check) in [
        (
            "en",
            "We could not confirm the purchase outcome.",
            "Check your season pass before trying again.",
        ),
        (
            "pl",
            "Nie udało się potwierdzić wyniku zakupu.",
            "Sprawdź swoją przepustkę sezonową przed ponowną próbą.",
        ),
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::post(format!("/{lang}/pass/{}/buy", db.season.id))
                    .header(header::COOKIE, &cookie)
                    .header(header::ORIGIN, "https://portal.example.invalid")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!("_csrf={csrf}&operation={operation}")))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let html = String::from_utf8(to_bytes(response.into_body(), 64000).await?.to_vec())?;
        assert!(html.contains(notice));
        assert!(html.contains(&format!(r#"<a href="/{lang}/pass">{check}</a>"#)));
    }
    blocker.rollback().await?;
    let response = router
        .clone()
        .oneshot(
            Request::post(&uri)
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("operation={operation}")))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(!db.service().progress(db.account, db.season.id).await?.paid);
    oteryn_db::test_support::coin_chargeback_hold(&db.pool, db.account).await?;
    for held in [true, false] {
        if !held {
            sqlx::query("DELETE FROM coin_purchase_holds WHERE account_id=$1")
                .bind(db.account)
                .execute(&db.pool)
                .await?;
        }
        let response = router
            .clone()
            .oneshot(
                Request::post(&uri)
                    .header(header::COOKIE, &cookie)
                    .header(header::ORIGIN, "https://portal.example.invalid")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!("_csrf={csrf}&operation={operation}")))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
    ledger
        .adjust(
            Uuid::now_v7(),
            db.account,
            10,
            db.account,
            "Synthetic debt repayment",
        )
        .await?;
    let response = router
        .clone()
        .oneshot(
            Request::post(&uri)
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "https://portal.example.invalid")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={csrf}&operation={operation}")))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    db.service().record(&db.event(0)).await?;
    db.service().record(&db.event(1)).await?;
    let claim_operation = Uuid::now_v7();
    for (reward, status) in [
        (db.season.rewards[0].id, StatusCode::SEE_OTHER),
        (db.season.rewards[1].id, StatusCode::CONFLICT),
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::post(format!("/en/pass/{}/claim", db.season.id))
                    .header(header::COOKIE, &cookie)
                    .header(header::ORIGIN, "https://portal.example.invalid")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "_csrf={csrf}&operation={claim_operation}&reward={reward}"
                    )))?,
            )
            .await?;
        assert_eq!(response.status(), status);
    }
    let deliveries: i64 = sqlx::query_scalar("SELECT count(*) FROM synthetic_deliveries")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(deliveries, 1);
    let response = router
        .oneshot(
            Request::post(&uri)
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "https://portal.example.invalid")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={csrf}&operation=bad")))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    db.close().await
}

#[tokio::test]
async fn postgres_store_wallet_receipt_cannot_buy_a_pass() -> TestResult {
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let ledger = oteryn_wallet::Ledger::new(
        db.pool.clone(),
        oteryn_wallet::WalletFlags { enabled: true },
        WalletAuthority,
        WalletAuthority,
        WalletAuthority,
    );
    ledger
        .adjust(
            Uuid::now_v7(),
            db.account,
            200,
            db.account,
            "synthetic test credit",
        )
        .await?;
    let operation = Uuid::now_v7();
    // Exact debit produced by Store, without a pass purchase receipt.
    let mut store_tx = db.pool.begin().await?;
    let receipt = ledger
        .clone()
        .with_adjustment_kind(oteryn_wallet::AdjustmentKind::StorePurchase)
        .adjust_in(
            &mut store_tx,
            operation,
            db.account,
            -100,
            db.account,
            &format!("store-purchase:{operation}"),
        )
        .await?;
    assert!(!receipt.replayed);
    store_tx.commit().await?;
    let service = Passes::new(
        db.pool.clone(),
        Flags {
            enabled: true,
            paid: true,
            rewards: true,
        },
        Trusted,
        Wallet::new(ledger.clone()),
        Wire,
    );
    assert!(matches!(
        service.buy(db.account, db.season.id, operation).await,
        Err(Error::Conflict)
    ));
    assert!(!service.progress(db.account, db.season.id).await?.paid);
    assert_eq!(ledger.balance(db.account).await?.available, 100);
    db.close().await
}

#[tokio::test]
async fn postgres_expired_season_reconciles_receipts() -> TestResult {
    let started = std::time::Instant::now();
    let db = Db::required().await?;
    let s = db.service();
    let event = db.event(0);
    s.record(&event).await?;
    s.record(&db.event(1)).await?;
    let buy = Uuid::now_v7();
    s.buy(db.account, db.season.id, buy).await?;
    let claim = Uuid::now_v7();
    let reward = db.season.rewards[0].id;
    let receipt = s.claim(db.account, db.season.id, reward, claim).await?;
    let delivery: Uuid =
        sqlx::query_scalar("SELECT id FROM synthetic_deliveries WHERE operation_id=$1")
            .bind(claim)
            .fetch_one(&db.pool)
            .await?;
    assert_ne!(delivery, claim);
    assert_eq!(
        receipt,
        Claim {
            operation: claim,
            delivery
        }
    );
    db.end_season().await?;
    assert!(s.buy(db.account, db.season.id, buy).await?.paid);
    assert_eq!(
        s.claim(db.account, db.season.id, reward, claim).await?,
        Claim {
            operation: claim,
            delivery
        }
    );
    assert_eq!(s.record(&event).await?.xp, 15);
    let fresh_event = Event {
        id: Uuid::now_v7(),
        ..event.clone()
    };
    assert!(matches!(s.record(&fresh_event).await, Err(Error::Denied)));
    assert!(
        s.buy(db.account, db.season.id, Uuid::now_v7())
            .await
            .is_err()
    );
    assert!(
        s.claim(
            db.account,
            db.season.id,
            db.season.rewards[1].id,
            Uuid::now_v7()
        )
        .await
        .is_err()
    );
    let fresh_account = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale) VALUES($1,'pass-fresh@example.invalid','unused','active',now(),'en')")
        .bind(fresh_account).execute(&db.pool).await?;
    sqlx::query("INSERT INTO synthetic_wallet VALUES($1,200)")
        .bind(fresh_account)
        .execute(&db.pool)
        .await?;
    assert!(matches!(
        s.buy(fresh_account, db.season.id, Uuid::now_v7()).await,
        Err(Error::Denied)
    ));
    let counts:(i64,i64)=sqlx::query_as("SELECT (SELECT count(*) FROM synthetic_debits),(SELECT count(*) FROM synthetic_deliveries)").fetch_one(&db.pool).await?;
    assert_eq!(counts, (1, 1));
    db.close().await?;
    eprintln!(
        "postgres_expired_season_reconciles_receipts duration={:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_platform_purchase_reconciles_and_refuses_changed_account() -> TestResult {
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let service = Passes::new(
        db.pool.clone(),
        Flags {
            enabled: true,
            paid: true,
            rewards: true,
        },
        platform::AccountAuthority,
        platform::payment(db.pool.clone(), true),
        Wire,
    );
    assert!(matches!(
        service.record(&db.event(0)).await,
        Err(Error::Unavailable)
    ));
    assert_eq!(service.overview(db.account).await?.progress.xp, 0);
    assert!(matches!(
        service.overview(Uuid::nil()).await,
        Err(Error::Invalid)
    ));
    assert!(matches!(
        service.overview(Uuid::now_v7()).await,
        Err(Error::Denied)
    ));
    let operation = Uuid::now_v7();
    assert!(matches!(
        service.buy(db.account, db.season.id, Uuid::nil()).await,
        Err(Error::Invalid)
    ));
    assert!(matches!(
        service.buy(db.account, db.season.id, operation).await,
        Err(Error::Denied)
    ));
    let ledger = oteryn_wallet::Ledger::new(
        db.pool.clone(),
        oteryn_wallet::WalletFlags { enabled: true },
        WalletAuthority,
        WalletAuthority,
        WalletAuthority,
    );
    ledger
        .adjust(Uuid::now_v7(), db.account, 100, db.account, "Test funding")
        .await?;
    let (first, retry) = tokio::join!(
        service.buy(db.account, db.season.id, operation),
        service.buy(db.account, db.season.id, operation)
    );
    assert!(first?.paid);
    assert!(retry?.paid);

    let other = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale) VALUES($1,'other-pass@example.invalid','unused','active',now(),'en')")
        .bind(other)
        .execute(&db.pool)
        .await?;
    assert!(matches!(
        service.buy(other, db.season.id, operation).await,
        Err(Error::Conflict)
    ));
    assert!(!service.progress(other, db.season.id).await?.paid);
    sqlx::query("UPDATE accounts SET email_verified_at=NULL WHERE id=$1")
        .bind(other)
        .execute(&db.pool)
        .await?;
    assert!(matches!(service.overview(other).await, Err(Error::Denied)));
    let deltas: Vec<i64> = sqlx::query_scalar(
        "SELECT available_delta FROM wallet_entries WHERE account_id=$1 ORDER BY available_delta",
    )
    .bind(db.account)
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(deltas, [-100, 100]);
    assert_eq!(
        ledger.balance(db.account).await?.available,
        deltas.iter().sum::<i64>()
    );
    let audited: (i64, i64) = sqlx::query_as(
        "SELECT (before->>'available')::bigint,(after->>'available')::bigint FROM audit_log WHERE action='pass.purchase.debited' AND request_id=$1",
    )
    .bind(operation)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(audited, (100, 0));
    db.close().await
}

async fn wait_for_blocked(
    observer: &PgPool,
    holder: i32,
) -> std::result::Result<i32, Box<dyn std::error::Error>> {
    Ok(tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let blocked: Option<i32> = sqlx::query_scalar(
                "SELECT pid FROM pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock' AND $1=ANY(pg_blocking_pids(pid)) LIMIT 1",
            )
            .bind(holder)
            .fetch_optional(observer)
            .await?;
            if let Some(pid) = blocked {
                return Ok::<_, sqlx::Error>(pid);
            }
            tokio::task::yield_now().await;
        }
    })
    .await??)
}

#[tokio::test]
async fn postgres_purchase_key_waits_for_in_flight_receipt_before_refusing_unknown_season()
-> TestResult {
    let db = Db::required().await?;
    let ledger = oteryn_wallet::Ledger::new(
        db.pool.clone(),
        oteryn_wallet::WalletFlags { enabled: true },
        WalletAuthority,
        WalletAuthority,
        WalletAuthority,
    );
    ledger
        .adjust(Uuid::now_v7(), db.account, 100, db.account, "Test funding")
        .await?;
    let service = Passes::new(
        db.pool.clone(),
        Flags {
            enabled: true,
            paid: true,
            rewards: true,
        },
        platform::AccountAuthority,
        platform::payment(db.pool.clone(), true),
        Wire,
    );

    // Keep two established connections available for the contenders.
    let (mut blocker, first, second) =
        tokio::try_join!(db.pool.begin(), db.pool.acquire(), db.pool.acquire())?;
    drop((first, second));
    let holder: i32 = sqlx::query_scalar(
        "SELECT pg_backend_pid() FROM wallet_accounts WHERE account_id=$1 FOR UPDATE",
    )
    .bind(db.account)
    .fetch_one(&mut *blocker)
    .await?;
    let op = Uuid::now_v7();
    let unknown_season = Uuid::now_v7();
    let mut purchase = std::pin::pin!(service.buy(db.account, db.season.id, op));
    let buyer = tokio::select! {
        result = &mut purchase => return Err(format!("purchase completed before the Wallet lock was released: {result:?}").into()),
        waiting = wait_for_blocked(&db.admin, holder) => waiting?,
    };
    let mut mismatch = std::pin::pin!(service.buy(db.account, unknown_season, op));
    tokio::select! {
        result = &mut mismatch => return Err(format!("different-season replay completed before the purchase: {result:?}").into()),
        waiting = wait_for_blocked(&db.admin, buyer) => { waiting?; },
    }
    blocker.rollback().await?;
    let (purchase, mismatch) = tokio::join!(purchase, mismatch);
    assert!(purchase?.paid);
    assert!(matches!(mismatch, Err(Error::Conflict)));
    let purchases: Vec<i64> =
        sqlx::query_scalar("SELECT available_delta FROM wallet_entries WHERE operation_id=$1")
            .bind(op)
            .fetch_all(&db.pool)
            .await?;
    assert_eq!(purchases, [-100]);
    assert_eq!(ledger.balance(db.account).await?.available, 0);
    db.close().await
}

#[tokio::test]
async fn postgres_overview_uses_one_snapshot_during_first_progress() -> TestResult {
    let db = Db::required().await?;
    let service = db.service();
    let mut writer = db.pool.begin().await?;
    sqlx::query("LOCK TABLE pass_challenge_progress IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *writer)
        .await?;
    let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *writer)
        .await?;
    // Prepare the first committed progress state behind the table lock.
    let challenge = &db.season.challenges[0];
    sqlx::query("INSERT INTO pass_progress (account_id,season_id,xp) VALUES ($1,$2,$3)")
        .bind(db.account)
        .bind(db.season.id)
        .bind(challenge.xp)
        .execute(&mut *writer)
        .await?;
    sqlx::query("INSERT INTO pass_challenge_progress (account_id,season_id,challenge_id,amount) VALUES ($1,$2,$3,$4)")
        .bind(db.account).bind(db.season.id).bind(challenge.id).bind(challenge.target)
        .execute(&mut *writer).await?;
    // Establish a connection before starting the overview's bounded transaction.
    drop(db.pool.acquire().await?);
    let mut overview = std::pin::pin!(service.overview(db.account));
    tokio::select! {
        result = &mut overview => return Err(format!("overview completed before the challenge lock was released: {result:?}").into()),
        waiting = wait_for_blocked(&db.admin, holder) => { waiting?; },
    }
    writer.commit().await?;

    let before = overview.await?;
    assert_eq!(before.progress.xp, 0);
    assert!(before.challenges.iter().all(|view| view.amount == 0));
    let after = service.overview(db.account).await?;
    assert_eq!(after.progress.xp, challenge.xp);
    assert!(
        after
            .challenges
            .iter()
            .any(|view| { view.definition.id == challenge.id && view.amount == challenge.target })
    );
    db.close().await
}

#[tokio::test]
async fn postgres_overview_sheds_held_challenge_lock() -> TestResult {
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let service = db.service();
    let mut writer = db.pool.begin().await?;
    sqlx::query("LOCK TABLE pass_challenge_progress IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *writer)
        .await?;
    drop(db.pool.acquire().await?);

    let result = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        service.overview(db.account),
    )
    .await?;
    match result {
        Err(Error::Database(sqlx::Error::Database(error))) => {
            assert_eq!(error.code().as_deref(), Some("55P03"));
        }
        other => return Err(format!("expected a PostgreSQL lock timeout, got {other:?}").into()),
    }

    writer.rollback().await?;
    service.overview(db.account).await?;
    db.close().await
}

#[tokio::test]
async fn puzzle_progress_uses_owned_season_facts_once() -> TestResult {
    let db = Db::required().await?;
    let service = Passes::new(
        db.pool.clone(),
        Flags {
            enabled: true,
            ..Flags::default()
        },
        platform::AccountAuthority,
        Unavailable,
        Unavailable,
    );
    let season = db.season.id;
    let challenge = db.season.challenges[1].id;
    let other = Uuid::now_v7();
    let version = Uuid::now_v7();
    let mut tx = db.edit_published().await?;
    sqlx::query("UPDATE pass_challenges SET metric=$2,target=2 WHERE id=$1")
        .bind(challenge)
        .bind(PUZZLES_SOLVED)
        .execute(&mut *tx)
        .await?;
    db.commit_published(tx).await?;
    sqlx::query(
        "INSERT INTO accounts (id,email,password_hash,status,email_verified_at,locale)
         VALUES ($1,'another-player@example.invalid','unused','active',now(),'en')",
    )
    .bind(other)
    .execute(&db.pool)
    .await?;
    sqlx::query(
        "INSERT INTO world_versions (id,source_commit,status) VALUES ($1,repeat('a',40),'ready')",
    )
    .bind(version)
    .execute(&db.pool)
    .await?;

    // A wrong answer, another player's solve and a solve outside this season
    // cannot contribute. Two independent correct answers can.
    let mut first = Uuid::nil();
    for (i, owner, correct, in_season) in [
        (1, db.account, false, true),
        (2, db.account, true, false),
        (3, other, true, true),
        (4, db.account, true, true),
        (5, db.account, true, true),
    ] {
        let puzzle = Uuid::now_v7();
        let answer = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO puzzles_daily(id,day,kind,world_version,definition)
             VALUES ($1,CURRENT_DATE-$2,'quiz',$3,'{}')",
        )
        .bind(puzzle)
        .bind(i)
        .bind(version)
        .execute(&db.pool)
        .await?;
        if i == 5 {
            assert_eq!(
                service
                    .sync_puzzles(db.account, season, challenge)
                    .await?
                    .xp,
                0
            );
            assert_eq!(service.sync_puzzles(other, season, challenge).await?.xp, 0);
        }
        sqlx::query(
            "INSERT INTO puzzles_answers(id,account_id,puzzle_id,choice,correct,created_at)
             SELECT $1,$2,$3,0,$4,CASE WHEN $5 THEN now() ELSE starts_at-interval '1 minute' END
             FROM pass_seasons WHERE id=$6",
        )
        .bind(answer)
        .bind(owner)
        .bind(puzzle)
        .bind(correct)
        .bind(in_season)
        .bind(season)
        .execute(&db.pool)
        .await?;
        if i == 4 {
            first = answer;
        }
    }
    let (one, two) = tokio::join!(
        service.sync_puzzles(db.account, season, challenge),
        service.sync_puzzles(db.account, season, challenge)
    );
    assert_eq!(one?.xp, 5);
    assert_eq!(two?.xp, 5);
    let view = service.overview(db.account).await?;
    assert_eq!(view.challenges[1].amount, 2);
    assert_eq!(view.progress.xp, 5);
    let recorded: i64 = sqlx::query_scalar("SELECT count(*) FROM pass_events WHERE account_id=$1")
        .bind(db.account)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(recorded, 2);

    assert!(matches!(
        service
            .sync_puzzles(db.account, Uuid::now_v7(), challenge)
            .await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        service
            .sync_puzzles(db.account, season, db.season.challenges[0].id)
            .await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        service.sync_puzzles(db.account, season, Uuid::nil()).await,
        Err(Error::Invalid)
    ));
    sqlx::query("UPDATE pass_events SET amount=2 WHERE event_id=$1")
        .bind(first)
        .execute(&db.pool)
        .await?;
    assert!(matches!(
        service.sync_puzzles(db.account, season, challenge).await,
        Err(Error::Conflict)
    ));

    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(db.account)
        .execute(&db.pool)
        .await?;
    assert!(matches!(
        service.sync_puzzles(db.account, season, challenge).await,
        Err(Error::Denied)
    ));
    db.close().await
}

fn premium_reward(id: Uuid, paid: bool, xp: i64, days: i32) -> Reward {
    Reward {
        id,
        paid,
        xp,
        kind: RewardKind::PremiumTime,
        grant_key: PREMIUM_KEY.into(),
        grant_revision: PREMIUM_REVISION.into(),
        premium_days: Some(days),
    }
}

#[test]
fn premium_rewards_need_whole_days_within_both_limits() {
    let valid = |rewards: Vec<Reward>| {
        let mut s = season(OffsetDateTime::now_utc());
        s.rewards = rewards;
        s.validate().is_ok()
    };
    let reward = |days| premium_reward(Uuid::now_v7(), false, 5, days);
    for (days, accepted) in [(-1, false), (0, false), (1, true), (30, true), (31, false)] {
        assert_eq!(valid(vec![reward(days)]), accepted, "{days}");
    }
    assert!(valid(vec![reward(30), reward(26)]));
    assert!(!valid(vec![reward(30), reward(27)]));
    let mut bad = reward(7);
    bad.premium_days = None;
    assert!(!valid(vec![bad]));
    let mut bad = reward(7);
    bad.grant_key = "other".into();
    assert!(!valid(vec![bad]));
    let mut bad = reward(7);
    bad.kind = RewardKind::Cosmetic;
    assert!(!valid(vec![bad.clone()]));
    bad.grant_key = "synthetic.frame".into();
    assert!(!valid(vec![bad.clone()]));
    bad.premium_days = None;
    assert!(valid(vec![bad]));
}

#[test]
fn reward_definitions_fix_the_premium_grant_fields() -> TestResult {
    let id = Uuid::now_v7();
    let premium: Reward = serde_json::from_value(serde_json::json!({
        "id": id, "paid": true, "xp": 5, "kind": "PREMIUM_TIME", "premium_days": 7,
    }))?;
    assert!(premium.valid_grant());
    assert_eq!(premium.grant_key, "premium_time");
    let older: Reward = serde_json::from_value(serde_json::json!({
        "id": id, "paid": true, "xp": 5, "grant_key": "test.frame", "grant_revision": "1",
    }))?;
    assert_eq!(older.kind, RewardKind::Cosmetic);
    assert!(older.valid_grant());
    let bare: Reward = serde_json::from_value(serde_json::json!({
        "id": id, "paid": true, "xp": 5,
    }))?;
    assert!(!bare.valid_grant());
    for (field, value) in [
        ("kind", serde_json::json!("COINS")),
        ("premium_days", serde_json::json!(1.5)),
        ("coins", serde_json::json!(5)),
    ] {
        let mut definition = serde_json::json!({
            "id": id, "paid": true, "xp": 5, "kind": "PREMIUM_TIME", "premium_days": 7,
        });
        definition[field] = value;
        assert!(serde_json::from_value::<Reward>(definition).is_err());
    }
    Ok(())
}

impl Db {
    /// Rewards that give 7 free and 10 paid Premium days.
    async fn use_premium_rewards(&self) -> TestResult {
        let mut tx = self.edit_published().await?;
        for (reward, days) in self.season.rewards.iter().zip([7, 10]) {
            sqlx::query("UPDATE pass_rewards SET kind='PREMIUM_TIME',grant_key='premium_time',grant_revision='1',premium_days=$2 WHERE id=$1")
                .bind(reward.id)
                .bind(days)
                .execute(&mut *tx)
                .await?;
        }
        self.commit_published(tx).await?;
        Ok(())
    }
    fn premium(&self, rewards: bool) -> Passes<Trusted, Coins, platform::PremiumRewards> {
        Passes::new(
            self.pool.clone(),
            Flags {
                enabled: true,
                paid: true,
                rewards,
            },
            Trusted,
            Coins,
            platform::PremiumRewards::new(self.pool.clone(), rewards),
        )
    }
    async fn premium_grants(
        &self,
    ) -> std::result::Result<Vec<(Uuid, Option<i32>)>, Box<dyn std::error::Error>> {
        Ok(sqlx::query_as("SELECT request_id,duration_days FROM premium_ledger WHERE account_id=$1 ORDER BY lifecycle_revision")
            .bind(self.account)
            .fetch_all(&self.pool)
            .await?)
    }
    async fn balance(&self) -> std::result::Result<i64, Box<dyn std::error::Error>> {
        Ok(
            sqlx::query_scalar("SELECT balance FROM synthetic_wallet WHERE account_id=$1")
                .bind(self.account)
                .fetch_one(&self.pool)
                .await?,
        )
    }
    async fn end_season(&self) -> TestResult {
        let mut tx = self.edit_published().await?;
        sqlx::query("UPDATE pass_seasons SET starts_at=starts_at-interval '42 days',ends_at=clock_timestamp()-interval '1 second'")
            .execute(&mut *tx)
            .await?;
        self.commit_published(tx).await?;
        Ok(())
    }
}

#[tokio::test]
async fn postgres_premium_reward_reaches_the_game_snapshot_once() -> TestResult {
    let db = Db::required().await?;
    db.use_premium_rewards().await?;
    let service = db.premium(true);
    let [free, paid] = [db.season.rewards[0].id, db.season.rewards[1].id];
    service.record(&db.event(0)).await?;
    service.record(&db.event(1)).await?;
    // Two tabs hold different operations for the same reward.
    let (a, b) = tokio::join!(
        service.claim(db.account, db.season.id, free, Uuid::now_v7()),
        service.claim(db.account, db.season.id, free, Uuid::now_v7())
    );
    let claimed = match (a, b) {
        (Ok(claim), Err(Error::Conflict)) | (Err(Error::Conflict), Ok(claim)) => claim,
        result => {
            return Err(format!("expected one claim and one conflict, got {result:?}").into());
        }
    };
    // A double click repeats one operation.
    assert_eq!(
        service
            .claim(db.account, db.season.id, free, claimed.operation)
            .await?,
        claimed
    );
    assert_eq!(db.premium_grants().await?, [(claimed.delivery, Some(7))]);

    // The paid track needs a purchase.
    assert!(matches!(
        service
            .claim(db.account, db.season.id, paid, Uuid::now_v7())
            .await,
        Err(Error::Denied)
    ));
    assert_eq!(db.premium_grants().await?.len(), 1);
    service
        .buy(db.account, db.season.id, Uuid::now_v7())
        .await?;
    let operation = Uuid::now_v7();
    let (a, b) = tokio::join!(
        service.claim(db.account, db.season.id, paid, operation),
        service.claim(db.account, db.season.id, paid, operation)
    );
    let second = a?;
    assert_eq!(b?, second);
    assert_eq!(
        db.premium_grants().await?,
        [(claimed.delivery, Some(7)), (second.delivery, Some(10))]
    );

    // Game reads both grants through the same snapshot as referral Premium.
    let (from, until): (OffsetDateTime, OffsetDateTime) = sqlx::query_as(
        "SELECT effective_from,effective_until FROM premium_ledger WHERE account_id=$1 ORDER BY lifecycle_revision DESC LIMIT 1",
    )
    .bind(db.account)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(until - from, Duration::days(7 + 10));
    let ledger = oteryn_store::premium::repository::Ledger::new(
        db.pool.clone(),
        std::sync::Arc::new(platform::AccountAuthority),
        true,
    );
    let snapshot: serde_json::Value = serde_json::from_slice(
        &ledger
            .snapshot(db.account, &"4f".repeat(16), &"a".repeat(40))
            .await?,
    )?;
    assert_eq!(snapshot["account_id"], db.account.to_string());
    assert_eq!(snapshot["entitlement_state"], "ACTIVE");
    assert_eq!(snapshot["lifecycle_revision"], 2);
    let audited: i64 = sqlx::query_scalar("SELECT count(*) FROM premium_audit WHERE account_id=$1 AND event_name='products.premium_granted'")
        .bind(db.account)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(audited, 2);

    // The page shows the exact days and both claims.
    let view = service.overview(db.account).await?;
    assert!(
        view.rewards
            .iter()
            .all(|reward| reward.claim.is_some() && !reward.eligible)
    );
    db.close().await
}

#[tokio::test]
async fn postgres_pass_grant_checks_the_stored_reward_and_repeats_safely() -> TestResult {
    let db = Db::required().await?;
    let ledger = |enabled| {
        oteryn_store::premium::repository::Ledger::new(
            db.pool.clone(),
            std::sync::Arc::new(platform::AccountAuthority),
            enabled,
        )
    };
    let [free, paid] = [db.season.rewards[0].id, db.season.rewards[1].id];
    db.service().record(&db.event(0)).await?;
    db.service().record(&db.event(1)).await?;
    // Cosmetic, unbought paid and unknown rewards give nothing.
    let denied = async |reward| {
        let mut tx = db.pool.begin().await?;
        let result = ledger(true)
            .grant_pass_in(&mut tx, db.account, db.season.id, reward)
            .await;
        tx.rollback().await?;
        Ok::<_, sqlx::Error>(matches!(result, Err(oteryn_store::premium::Error::Denied)))
    };
    assert!(denied(free).await?);
    db.use_premium_rewards().await?;
    assert!(denied(paid).await?);
    assert!(denied(Uuid::now_v7()).await?);
    let mut tx = db.pool.begin().await?;
    assert!(matches!(
        ledger(false)
            .grant_pass_in(&mut tx, db.account, db.season.id, free)
            .await,
        Err(oteryn_store::premium::Error::Disabled)
    ));
    let first = ledger(true)
        .grant_pass_in(&mut tx, db.account, db.season.id, free)
        .await?;
    let again = ledger(true)
        .grant_pass_in(&mut tx, db.account, db.season.id, free)
        .await?;
    assert_eq!(first, again);
    tx.commit().await?;
    assert_eq!(db.premium_grants().await?, [(first.0, Some(7))]);
    db.close().await
}

#[tokio::test]
async fn postgres_undeliverable_rewards_stop_publication_and_purchase() -> TestResult {
    let db = Db::required().await?;
    let published = async || {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pass_seasons")
            .fetch_one(&db.pool)
            .await
    };
    let next = |rewards| {
        let mut next = season(OffsetDateTime::now_utc() + Duration::days(100));
        if let Some(days) = rewards {
            next.rewards = vec![premium_reward(Uuid::now_v7(), true, 15, days)];
        }
        next
    };
    // The season holds cosmetics, which the production adapter cannot deliver.
    let on = db.premium(true);
    assert!(!on.overview(db.account).await?.can_buy);
    assert!(matches!(
        on.buy(db.account, db.season.id, Uuid::now_v7()).await,
        Err(Error::RewardsUnavailable)
    ));
    assert!(matches!(
        on.publish(db.account, &next(None)).await,
        Err(Error::RewardsUnavailable)
    ));
    db.use_premium_rewards().await?;
    let off = db.premium(false);
    let view = off.overview(db.account).await?;
    assert!(!view.can_buy && !view.deliverable);
    assert!(matches!(
        off.buy(db.account, db.season.id, Uuid::now_v7()).await,
        Err(Error::RewardsUnavailable)
    ));
    assert!(matches!(
        off.publish(db.account, &next(Some(7))).await,
        Err(Error::RewardsUnavailable)
    ));
    assert_eq!(db.balance().await?, 200);
    assert!(!off.progress(db.account, db.season.id).await?.paid);
    assert_eq!(published().await?, 1);
    let view = on.overview(db.account).await?;
    assert!(view.can_buy && view.deliverable);
    on.buy(db.account, db.season.id, Uuid::now_v7()).await?;
    on.publish(db.account, &next(Some(7))).await?;
    assert_eq!(db.balance().await?, 100);
    assert_eq!(published().await?, 2);
    db.close().await
}

#[tokio::test]
async fn postgres_season_without_rewards_is_not_sold() -> TestResult {
    let db = Db::required().await?;
    db.use_premium_rewards().await?;
    let service = db.premium(true);
    assert!(service.overview(db.account).await?.can_buy);
    let mut tx = db.edit_published().await?;
    sqlx::query("DELETE FROM pass_rewards WHERE season_id=$1")
        .bind(db.season.id)
        .execute(&mut *tx)
        .await?;
    db.commit_published(tx).await?;
    let view = service.overview(db.account).await?;
    assert!(view.rewards.is_empty() && !view.can_buy && !view.deliverable);
    assert!(matches!(
        service.buy(db.account, db.season.id, Uuid::now_v7()).await,
        Err(Error::RewardsUnavailable)
    ));
    assert_eq!(db.balance().await?, 200);
    assert!(!service.progress(db.account, db.season.id).await?.paid);
    db.close().await
}

#[tokio::test]
async fn postgres_earned_premium_waits_for_the_flag_and_outlives_the_season() -> TestResult {
    let db = Db::required().await?;
    db.use_premium_rewards().await?;
    let [free, paid] = [db.season.rewards[0].id, db.season.rewards[1].id];
    let on = db.premium(true);
    let purchase = Uuid::now_v7();
    on.buy(db.account, db.season.id, purchase).await?;
    on.record(&db.event(0)).await?;
    on.record(&db.event(1)).await?;
    assert!(on.past_rewards(db.account).await?.is_empty());

    let off = db.premium(false);
    assert!(matches!(
        off.claim(db.account, db.season.id, free, Uuid::now_v7())
            .await,
        Err(Error::Disabled)
    ));
    // Replaying a finished purchase still reports it.
    assert!(off.buy(db.account, db.season.id, purchase).await?.paid);
    db.end_season().await?;
    let kept = off.past_rewards(db.account).await?;
    assert_eq!(
        kept.iter()
            .map(|item| (item.season, item.reward.definition.id, item.reward.eligible))
            .collect::<Vec<_>>(),
        [(db.season.id, free, false), (db.season.id, paid, false)]
    );
    assert!(db.premium_grants().await?.is_empty());

    // Closing sales does not hold back a track that is already paid for.
    let unsold = Passes::new(
        db.pool.clone(),
        Flags {
            enabled: true,
            paid: false,
            rewards: true,
        },
        Trusted,
        Coins,
        platform::PremiumRewards::new(db.pool.clone(), true),
    );
    for reward in [free, paid] {
        unsold
            .claim(db.account, db.season.id, reward, Uuid::now_v7())
            .await?;
    }
    assert_eq!(
        db.premium_grants()
            .await?
            .iter()
            .map(|(_, days)| *days)
            .collect::<Vec<_>>(),
        [Some(7), Some(10)]
    );
    let kept = on.past_rewards(db.account).await?;
    assert_eq!(kept.len(), 2);
    assert!(
        kept.iter()
            .all(|item| item.reward.claim.is_some() && !item.reward.eligible)
    );
    db.close().await
}

#[tokio::test]
async fn postgres_premium_limit_keeps_the_reward_unclaimed() -> TestResult {
    use oteryn_store::premium::{Change, Mutation, Operator, repository::Ledger};
    let db = Db::required().await?;
    db.use_premium_rewards().await?;
    let service = db.premium(true);
    service.record(&db.event(0)).await?;
    let ledger = Ledger::new(
        db.pool.clone(),
        std::sync::Arc::new(platform::AccountAuthority),
        true,
    );
    let staff = Operator {
        actor: Uuid::now_v7(),
        confirmed_mfa: true,
        permission: "products.premium.manage".into(),
    };
    let change = |change| Mutation {
        account: db.account,
        request: Uuid::now_v7(),
        change,
        reason: "Synthetic pass limit fixture".into(),
    };
    // Ten years of Premium leaves no room for the reward.
    for _ in 0..10 {
        ledger.mutate(&staff, &change(Change::Grant(366))).await?;
    }
    let reward = db.season.rewards[0].id;
    assert!(matches!(
        service
            .claim(db.account, db.season.id, reward, Uuid::now_v7())
            .await,
        Err(Error::PremiumLimit)
    ));
    let claims: i64 = sqlx::query_scalar("SELECT count(*) FROM pass_claims")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(claims, 0);
    ledger.mutate(&staff, &change(Change::Revoke)).await?;
    service
        .claim(db.account, db.season.id, reward, Uuid::now_v7())
        .await?;
    db.close().await
}

#[tokio::test]
async fn postgres_database_enforces_premium_reward_limits() -> TestResult {
    let db = Db::required().await?;
    const SEASON: &str = "INSERT INTO pass_seasons (id,starts_at,ends_at,price) VALUES ($1,now()+interval '100 days',now()+interval '142 days',50)";
    const INSERT: &str = "INSERT INTO pass_rewards (id,season_id,track,xp,kind,grant_key,grant_revision,premium_days) VALUES (uuidv7(),$1,'free',5,$2,$3,'1',$4)";
    let refused = |result: std::result::Result<_, sqlx::Error>| match result {
        // The guards of a published season use the same code without a constraint.
        Err(sqlx::Error::Database(error)) => {
            error.code().as_deref() == Some("23514") && error.constraint().is_some()
        }
        _ => false,
    };
    // Each case publishes its own season, because rewards arrive only with it.
    for (kind, key, days) in [
        ("PREMIUM_TIME", "premium_time", None),
        ("PREMIUM_TIME", "premium_time", Some(0)),
        ("PREMIUM_TIME", "premium_time", Some(31)),
        ("PREMIUM_TIME", "test.frame", Some(7)),
        ("COSMETIC", "test.frame", Some(7)),
        ("COINS", "test.frame", None),
    ] {
        let season = Uuid::now_v7();
        let mut tx = db.pool.begin().await?;
        sqlx::query(SEASON).bind(season).execute(&mut *tx).await?;
        let result = sqlx::query(INSERT)
            .bind(season)
            .bind(kind)
            .bind(key)
            .bind(days)
            .execute(&mut *tx)
            .await;
        assert!(refused(result), "{kind} {key} {days:?}");
        tx.rollback().await?;
    }
    for (last, allowed) in [(27, false), (26, true)] {
        let season = Uuid::now_v7();
        let mut tx = db.pool.begin().await?;
        sqlx::query(SEASON).bind(season).execute(&mut *tx).await?;
        sqlx::query(INSERT)
            .bind(season)
            .bind("PREMIUM_TIME")
            .bind("premium_time")
            .bind(30)
            .execute(&mut *tx)
            .await?;
        let result = sqlx::query(INSERT)
            .bind(season)
            .bind("PREMIUM_TIME")
            .bind("premium_time")
            .bind(last)
            .execute(&mut *tx)
            .await;
        if allowed {
            result?;
            tx.commit().await?;
        } else {
            assert!(refused(result), "30 + {last} days");
            tx.rollback().await?;
        }
    }
    let kinds: Vec<String> = sqlx::query_scalar(
        "SELECT kind FROM pass_rewards WHERE season_id=$1 AND premium_days IS NULL",
    )
    .bind(db.season.id)
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(kinds, ["COSMETIC", "COSMETIC"]);
    db.close().await
}

#[tokio::test]
async fn postgres_published_season_never_changes() -> TestResult {
    let db = Db::required().await?;
    let facts = async || {
        sqlx::query_scalar::<_, serde_json::Value>(
            "SELECT jsonb_build_array(
               (SELECT jsonb_agg(to_jsonb(s) ORDER BY id) FROM pass_seasons s),
               (SELECT jsonb_agg(to_jsonb(c) ORDER BY id) FROM pass_challenges c),
               (SELECT jsonb_agg(to_jsonb(r) ORDER BY id) FROM pass_rewards r))",
        )
        .fetch_one(&db.pool)
        .await
    };
    let before = facts().await?;
    let message = |result: std::result::Result<_, sqlx::Error>| match result {
        Err(sqlx::Error::Database(error)) => {
            format!("{}: {}", error.code().unwrap_or_default(), error.message())
        }
        Err(error) => format!("{error}"),
        Ok(()) => "accepted".to_owned(),
    };
    let immutable = "23514: published pass seasons are immutable";
    for change in [
        "UPDATE pass_seasons SET price=1",
        "UPDATE pass_challenges SET target=1",
        "UPDATE pass_rewards SET track='free'",
        "DELETE FROM pass_rewards",
        "DELETE FROM pass_challenges",
        "DELETE FROM pass_seasons",
    ] {
        let result = sqlx::query(change).execute(&db.pool).await.map(|_| ());
        assert_eq!(message(result), immutable, "{change}");
    }
    let late = "23514: challenges and rewards are added only when a season is published";
    for addition in [
        "INSERT INTO pass_challenges (id,season_id,source,metric,target,xp) VALUES (uuidv7(),$1,'portal','synthetic',1,1)",
        "INSERT INTO pass_rewards (id,season_id,track,xp,grant_key,grant_revision) VALUES (uuidv7(),$1,'paid',1,'synthetic.late','1')",
    ] {
        // The second one is a season that does not exist.
        for season in [db.season.id, Uuid::now_v7()] {
            let result = sqlx::query(addition)
                .bind(season)
                .execute(&db.pool)
                .await
                .map(|_| ());
            assert_eq!(message(result), late, "{addition}");
        }
    }
    assert_eq!(facts().await?, before);
    // Publication itself still adds its challenges and rewards.
    let next = season(OffsetDateTime::now_utc() + Duration::days(100));
    db.service().publish(db.account, &next).await?;
    let stored: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM pass_challenges WHERE season_id=$1),
                (SELECT count(*) FROM pass_rewards WHERE season_id=$1)",
    )
    .bind(next.id)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(
        stored,
        (
            i64::try_from(next.challenges.len())?,
            i64::try_from(next.rewards.len())?
        )
    );
    db.close().await
}
