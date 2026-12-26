use super::{
    Address, Error, FLAG, POLICY_REVISION, REASONS, Settings,
    command::{Command, Intent, digest},
    configured_router_from,
    store::{self, Change, Terms},
};
use crate::{
    rbac::{Authorizer, CheckContext, GamePermissionFlags},
    web::PortalIdentity,
};
use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, StatusCode},
};
use oteryn_web::ratelimit::RateLimiter;
use serde_json::Value;
use sqlx::{PgPool, postgres::PgPoolOptions};
use std::net::SocketAddr;
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

macro_rules! fixture {
    ($name:literal) => {
        include_bytes!(concat!(
            "../../../../../docs/contracts/fixtures/game-enforcement-wire-v2/",
            $name
        ))
    };
}

const PAGE: &str = "/en/admin/console/ip-bans";
const V4: &str = "192.0.2.17";
const V6: &str = "2001:db8::17";
const SETTINGS: Settings = Settings { policy_revision: 1 };

const fn terms(days: i64, reason_code: u16) -> Terms<'static> {
    Terms {
        days,
        reason_code,
        note: "case 41",
    }
}
const REVOKE: Change<'static> = Change::Revoke {
    reason_code: 7,
    note: "case 42",
};

fn id(n: u128) -> Uuid {
    Uuid::from_u128(0x019a0000_0000_7000_8000_000000000000 + n)
}

#[test]
fn addresses_have_one_spelling() {
    for (raw, canonical) in [
        ("192.0.2.17", "192.0.2.17"),
        (" 192.0.2.17 ", "192.0.2.17"),
        ("::ffff:192.0.2.17", "192.0.2.17"),
        ("::FFFF:C000:0211", "192.0.2.17"),
        ("2001:DB8:0:0:0:0:0:17", "2001:db8::17"),
        ("2001:db8:0:1:1:1:1:1", "2001:db8:0:1:1:1:1:1"),
        ("2001:0db8:0:0:1:0:0:1", "2001:db8::1:0:0:1"),
        ("2001:db8:1:0:0:0:0:0", "2001:db8:1::"),
        ("64:ff9b::192.0.2.17", "64:ff9b::c000:211"),
        ("::192.0.2.17", "::c000:211"),
    ] {
        let parsed = Address::parse(raw);
        assert_eq!(
            parsed.as_ref().map(Address::as_str),
            Some(canonical),
            "{raw}"
        );
        assert!(Address::canonical(canonical).is_some(), "{canonical}");
        assert_eq!(Address::canonical(raw).is_some(), raw == canonical, "{raw}");
        assert!(canonical.len() <= 39);
        assert!(!format!("{parsed:?}").contains(canonical));
    }
    for raw in [
        "",
        "192.0.2.0/24",
        "192.0.2.017",
        "192.0.2",
        "192.0.2.17:80",
        "192.0.2.17,192.0.2.18",
        "[2001:db8::17]",
        "2001:db8::17%eth0",
        "2001:db8::/32",
        "example.test",
        "0.0.0.0",
        "127.0.0.1",
        "::1",
        "::",
        "224.0.0.1",
        "ff02::1",
        "255.255.255.255",
        "::ffff:127.0.0.1",
    ] {
        assert!(Address::parse(raw).is_none(), "{raw}");
    }
}

#[test]
fn notes_do_not_carry_an_address() {
    use super::address::mentioned_in;
    for text in [
        "from 192.0.2.17",
        "192.0.2.17:7171",
        "seen at 192.0.2.17.",
        "range 192.0.2.0/24",
        "[2001:db8::17]",
        "ip=2001:DB8::17;",
        "x::ffff:192.0.2.17",
    ] {
        assert!(mentioned_in(text), "{text}");
    }
    for text in ["case 41", "at 12:30, build 1.2.3", "see ticket: 77", ""] {
        assert!(!mentioned_in(text), "{text}");
    }
}

#[test]
fn settings_are_off_by_default_and_refuse_a_bad_revision() {
    let with = |flag: Option<&'static str>, revision: Option<&'static str>| {
        Settings::from_lookup(&move |key| {
            match key {
                FLAG => flag,
                POLICY_REVISION => revision,
                _ => None,
            }
            .map(str::to_owned)
        })
    };
    for flag in [None, Some("false"), Some("1"), Some("TRUE")] {
        assert_eq!(with(flag, Some("0")), Ok(None));
    }
    assert_eq!(with(Some("true"), None), Ok(Some(SETTINGS)));
    assert_eq!(
        with(Some("true"), Some("7")),
        Ok(Some(Settings { policy_revision: 7 }))
    );
    for revision in ["", "0", "-1", "01", "+1", "1.0", "9223372036854775808"] {
        assert_eq!(
            with(Some("true"), Some(revision)),
            Err(Error::Unavailable),
            "{revision}"
        );
    }
}

fn apply() -> TestResult<Command> {
    Ok(Command {
        operation_id: id(0x601),
        sanction_stream_id: id(0x701),
        intent: Intent::Apply,
        decision_revision: 1,
        prior_decision_revision: None,
        policy_revision: 1,
        source_address: Address::canonical(V4).ok_or("address")?,
        effective_at_ms: Some(1_700_000_000_000),
        expires_at_ms: Some(1_700_604_800_000),
        reason_code: Some(1),
        decided_at_ms: 1_700_000_000_000,
        audit_ref: id(0x801),
        correlation_id: id(0x901),
    })
}

#[test]
fn commands_equal_the_published_bytes() -> TestResult {
    let six = Address::canonical(V6).ok_or("address")?;
    let apply_v6 = Command {
        operation_id: id(0x602),
        sanction_stream_id: id(0x702),
        source_address: six,
        effective_at_ms: Some(1_700_000_001_000),
        expires_at_ms: Some(1_700_086_401_000),
        reason_code: Some(3),
        decided_at_ms: 1_700_000_001_000,
        audit_ref: id(0x802),
        correlation_id: id(0x902),
        ..apply()?
    };
    let replace = Command {
        operation_id: id(0x603),
        intent: Intent::Replace,
        decision_revision: 2,
        prior_decision_revision: Some(1),
        effective_at_ms: Some(1_700_000_002_000),
        expires_at_ms: Some(1_701_209_602_000),
        reason_code: Some(2),
        decided_at_ms: 1_700_000_002_000,
        audit_ref: id(0x803),
        correlation_id: id(0x903),
        ..apply()?
    };
    let revoke = Command {
        operation_id: id(0x604),
        intent: Intent::Revoke,
        decision_revision: 3,
        prior_decision_revision: Some(2),
        effective_at_ms: None,
        expires_at_ms: None,
        reason_code: Some(6),
        decided_at_ms: 1_700_000_003_000,
        audit_ref: id(0x804),
        correlation_id: id(0x904),
        ..apply()?
    };
    let expire = Command {
        operation_id: id(0x605),
        intent: Intent::Expire,
        effective_at_ms: None,
        expires_at_ms: None,
        reason_code: None,
        correlation_id: id(0x905),
        ..apply_v6.clone()
    };
    let published: [(&Command, &[u8]); 5] = [
        (&apply()?, fixture!("command-apply-ipv4.json")),
        (&apply_v6, fixture!("command-apply-ipv6.json")),
        (&replace, fixture!("command-replace.json")),
        (&revoke, fixture!("command-revoke.json")),
        (&expire, fixture!("command-expire.json")),
    ];
    for (command, bytes) in published {
        assert_eq!(command.encode()?, bytes);
    }
    let result: Value = serde_json::from_slice(fixture!("result-applied.json"))?;
    assert_eq!(
        result["command_digest"],
        digest(fixture!("command-apply-ipv4.json"))
    );
    for invalid in [
        Command {
            prior_decision_revision: None,
            ..replace.clone()
        },
        Command {
            decision_revision: 1,
            ..replace.clone()
        },
        Command {
            reason_code: Some(1),
            ..expire.clone()
        },
        Command {
            effective_at_ms: Some(1),
            expires_at_ms: Some(2),
            ..revoke.clone()
        },
        Command {
            expires_at_ms: Some(1_700_000_000_000),
            ..apply()?
        },
        Command {
            operation_id: Uuid::from_u128(4),
            ..apply()?
        },
    ] {
        assert_eq!(invalid.encode(), Err(Error::Unavailable));
    }
    Ok(())
}

struct Db {
    _guard: oteryn_db::test_support::GlobalLockGuard,
    root: PgPool,
    pool: PgPool,
    schema: String,
}

impl Db {
    async fn open() -> TestResult<Option<Self>> {
        let (Ok(url), Some(guard)) = (
            std::env::var("PORTAL_TEST_DATABASE_URL"),
            oteryn_db::test_support::global_lock_guard().await?,
        ) else {
            eprintln!("SKIPPED: PORTAL_TEST_DATABASE_URL is not set");
            return Ok(None);
        };
        let root = PgPool::connect(&url).await?;
        let schema = format!("ip_bans_{}", Uuid::now_v7().simple());
        oteryn_db::test_support::create_fixture_schema(&root, &schema).await?;
        let search_path = schema.clone();
        let pool = PgPoolOptions::new()
            .after_connect(move |connection, _| {
                let search_path = search_path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path', $1, false)")
                        .bind(search_path)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        Ok(Some(Self {
            _guard: guard,
            root,
            pool,
            schema,
        }))
    }

    /// A signed-in staff account with a cookie for the page.
    async fn staff(&self, role: Option<&str>) -> TestResult<(CheckContext, String)> {
        let account: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,email_verified_at,password_hash,status,locale)
             VALUES ($1,now(),'fixture','active','en') RETURNING id",
        )
        .bind(format!("{}@example.test", Uuid::now_v7().simple()))
        .fetch_one(&self.pool)
        .await?;
        if let Some(role) = role {
            let granted = sqlx::query(
                "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2",
            )
            .bind(account)
            .bind(role)
            .execute(&self.pool)
            .await?;
            assert_eq!(granted.rows_affected(), 1, "{role}");
        }
        let (proof, cookie) = crate::test_staff::proof_with_cookie(&self.pool, account).await?;
        let context = CheckContext {
            account,
            require_staff_mfa: true,
            mfa_verified: true,
            session_proof: Some(proof),
        };
        Ok((context, cookie))
    }

    async fn step_up(&self, context: CheckContext) -> TestResult {
        let proof = context.session_proof.ok_or("session")?;
        sqlx::query(
            "UPDATE web_sessions SET data=data || jsonb_build_object('admin_control_step_up',
               jsonb_build_object('account',$2::text,
                 'step_up_at',floor(extract(epoch FROM clock_timestamp()))::bigint))
             WHERE id_hash=$1",
        )
        .bind(proof.session_hash.as_slice())
        .bind(context.account.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Staff who may ban, with a fresh step-up.
    async fn ready(&self) -> TestResult<CheckContext> {
        let (context, _) = self.staff(Some("game_master_senior")).await?;
        self.step_up(context).await?;
        Ok(context)
    }

    fn authority(&self) -> Authorizer<PortalIdentity> {
        Authorizer::new(
            self.pool.clone(),
            PortalIdentity::configured_from(self.pool.clone(), &|_| None),
        )
        .with_game_flags(GamePermissionFlags {
            enabled: true,
            deploy: false,
        })
    }

    async fn issue(
        &self,
        context: CheckContext,
        address: &str,
        terms: Terms<'_>,
    ) -> Result<Uuid, Error> {
        store::issue(
            &self.pool,
            &self.authority(),
            context,
            SETTINGS,
            address,
            terms,
        )
        .await
    }

    async fn change(
        &self,
        context: CheckContext,
        target: (Uuid, i64),
        change: Change<'_>,
    ) -> Result<(), Error> {
        store::change(
            &self.pool,
            &self.authority(),
            context,
            SETTINGS,
            target,
            change,
        )
        .await
    }

    async fn commands(&self) -> TestResult<Vec<Value>> {
        let rows: Vec<(i64, Vec<u8>, String)> = sqlx::query_as(
            "SELECT position,command,command_digest FROM ip_ban_commands ORDER BY position",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut commands = Vec::new();
        for (expected, (position, bytes, stored)) in (1..).zip(rows) {
            assert_eq!(position, expected, "positions have no gap");
            assert_eq!(digest(&bytes), stored);
            commands.push(serde_json::from_slice(&bytes)?);
        }
        Ok(commands)
    }

    /// Store what the game answered to the newest command of a lineage.
    async fn answered(&self, stream: Uuid, state: &str, code: &str, accepted: i64) -> TestResult {
        let stream_state = if accepted == 0 { "NONE" } else { "ACTIVE" };
        sqlx::query(
            "INSERT INTO ip_ban_results
               (operation_id,recovery_generation,receipt_revision,state,result_code,
                accepted_decision_revision,stream_state,effective_until_ms,terminal,result,result_digest)
             SELECT operation_id,1,1,$2,$3,$4,$5,NULL,true,'{}'::bytea,repeat('0',64)
               FROM ip_ban_commands WHERE sanction_stream_id=$1 ORDER BY position DESC LIMIT 1",
        )
        .bind(stream)
        .bind(state)
        .bind(code)
        .bind(accepted)
        .bind(stream_state)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Move the interval of one ban into the past.
    async fn end(&self, stream: Uuid) -> TestResult {
        sqlx::query(
            "UPDATE ip_bans SET effective_at_ms=effective_at_ms-400*86400000::bigint,
                    expires_at_ms=expires_at_ms-400*86400000::bigint
              WHERE sanction_stream_id=$1",
        )
        .bind(stream)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn state(&self, stream: Uuid) -> TestResult<(String, i64)> {
        Ok(sqlx::query_as(
            "SELECT state,decision_revision FROM ip_bans WHERE sanction_stream_id=$1",
        )
        .bind(stream)
        .fetch_one(&self.pool)
        .await?)
    }

    /// Every audit row about bans, as text.
    async fn audit(&self) -> TestResult<Vec<String>> {
        Ok(sqlx::query_scalar(
            "SELECT to_jsonb(a)::text FROM audit_log a
              WHERE action LIKE 'admin.ip_ban.%' ORDER BY action",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    async fn close(self) -> TestResult {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.root, &self.schema).await?;
        Ok(())
    }
}

#[tokio::test]
async fn one_staff_member_issues_replaces_and_revokes() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let staff = db.ready().await?;
    let stream = db.issue(staff, "::ffff:192.0.2.17", terms(7, 1)).await?;
    db.change(staff, (stream, 1), Change::Replace(terms(14, 2)))
        .await?;
    db.change(staff, (stream, 2), REVOKE).await?;
    assert_eq!(db.state(stream).await?, ("REVOKED".into(), 3));
    let commands = db.commands().await?;
    let facts: Vec<_> = commands
        .iter()
        .map(|command| {
            (
                command["intent"].as_str().unwrap_or_default().to_owned(),
                command["decision_revision"].as_i64(),
                command["prior_decision_revision"].as_i64(),
                command["reason_code"].as_i64(),
            )
        })
        .collect();
    assert_eq!(
        facts,
        [
            ("APPLY".to_owned(), Some(1), None, Some(1)),
            ("REPLACE".to_owned(), Some(2), Some(1), Some(2)),
            ("REVOKE".to_owned(), Some(3), Some(2), Some(7)),
        ]
    );
    for command in &commands {
        assert_eq!(command["source_address"], V4);
        assert_eq!(command["sanction_stream_id"], stream.to_string());
        assert_eq!(command["profile"], "IP_BAN");
    }
    let interval = |command: &Value| {
        command["expires_at_ms"]
            .as_i64()
            .zip(command["effective_at_ms"].as_i64())
            .map(|(end, start)| end - start)
    };
    assert_eq!(
        commands.iter().map(interval).collect::<Vec<_>>(),
        [Some(7 * 86_400_000), Some(14 * 86_400_000), None]
    );
    let audit = db.audit().await?;
    assert_eq!(audit.len(), 3);
    for row in &audit {
        assert!(row.contains(&stream.to_string()));
        assert!(!row.contains(V4) && !row.contains("case 4"), "{row}");
    }
    // A closed lineage takes no more decisions, and the address is free again.
    assert_eq!(
        db.change(staff, (stream, 3), REVOKE).await,
        Err(Error::Conflict)
    );
    assert_ne!(db.issue(staff, V4, terms(1, 1)).await?, stream);
    db.close().await
}

#[tokio::test]
async fn bad_input_and_missing_authority_write_nothing() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let staff = db.ready().await?;
    for (address, terms, error) in [
        ("192.0.2.0/24", terms(1, 1), Error::Address),
        (V4, terms(0, 1), Error::Days),
        (V4, terms(366, 1), Error::Days),
        (V4, terms(1, 0), Error::Reason),
        (V4, terms(1, 999), Error::Reason),
        (
            V4,
            Terms {
                note: " ",
                ..terms(1, 1)
            },
            Error::Note,
        ),
        (
            V4,
            Terms {
                note: "same as 192.0.2.18",
                ..terms(1, 1)
            },
            Error::Note,
        ),
    ] {
        assert_eq!(db.issue(staff, address, terms).await, Err(error));
    }
    let long = "x".repeat(501);
    let too_long = Terms {
        note: &long,
        ..terms(1, 1)
    };
    assert_eq!(db.issue(staff, V4, too_long).await, Err(Error::Note));
    assert_eq!(
        db.change(staff, (Uuid::now_v7(), 1), REVOKE).await,
        Err(Error::NotFound)
    );

    let (no_step_up, _) = db.staff(Some("game_master_senior")).await?;
    assert_eq!(
        db.issue(no_step_up, V4, terms(1, 1)).await,
        Err(Error::StepUp)
    );
    // The second factor is read from the stored session, not from the request.
    let no_mfa = db.ready().await?;
    sqlx::query("UPDATE web_sessions SET data=data-'mfa_grant' WHERE account_id=$1")
        .bind(no_mfa.account)
        .execute(&db.pool)
        .await?;
    assert_eq!(db.issue(no_mfa, V4, terms(1, 1)).await, Err(Error::Denied));
    for role in [None, Some("moderator")] {
        let (outsider, _) = db.staff(role).await?;
        db.step_up(outsider).await?;
        assert_eq!(
            db.issue(outsider, V4, terms(1, 1)).await,
            Err(Error::Denied)
        );
    }
    let written: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM ip_bans)+(SELECT count(*) FROM ip_ban_commands)
               +(SELECT position FROM ip_ban_counter)",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(written, 0);
    assert!(db.audit().await?.is_empty());
    db.close().await
}

#[tokio::test]
async fn concurrent_decisions_have_one_winner() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let (first, second) = (db.ready().await?, db.ready().await?);
    let (a, b) = tokio::join!(
        db.issue(first, V6, terms(1, 1)),
        db.issue(second, "2001:DB8:0:0:0:0:0:17", terms(2, 1)),
    );
    let stream = match (a, b) {
        (Ok(stream), Err(Error::Duplicate)) | (Err(Error::Duplicate), Ok(stream)) => stream,
        other => return Err(format!("{other:?}").into()),
    };
    let (a, b) = tokio::join!(
        db.change(first, (stream, 1), Change::Replace(terms(3, 1))),
        db.change(second, (stream, 1), REVOKE),
    );
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    assert_eq!(a.and(b), Err(Error::Conflict));
    assert_eq!(db.commands().await?.len(), 2);
    db.close().await
}

#[tokio::test]
async fn the_worker_expires_a_ban_once() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let staff = db.ready().await?;
    let ended = db.issue(staff, V4, terms(1, 1)).await?;
    let running = db.issue(staff, V6, terms(1, 1)).await?;
    assert_eq!(store::expire_due(&db.pool, 10).await?, 0);
    db.end(ended).await?;
    let (a, b) = tokio::join!(
        store::expire_due(&db.pool, 10),
        store::expire_due(&db.pool, 10)
    );
    assert_eq!(a? + b?, 1);
    assert_eq!(db.state(ended).await?, ("EXPIRED".into(), 1));
    assert_eq!(db.state(running).await?, ("ACTIVE".into(), 1));
    let commands = db.commands().await?;
    let [apply, _, expire] = commands.as_slice() else {
        return Err("three commands expected".into());
    };
    assert_eq!(expire["intent"], "EXPIRE");
    for member in [
        "sanction_stream_id",
        "decision_revision",
        "policy_revision",
        "source_address",
        "decided_at_ms",
        "audit_ref",
    ] {
        assert_eq!(expire[member], apply[member], "{member}");
    }
    for member in [
        "prior_decision_revision",
        "effective_at_ms",
        "expires_at_ms",
        "reason_code",
    ] {
        assert_eq!(expire[member], Value::Null, "{member}");
    }
    assert_eq!(
        db.change(staff, (ended, 1), Change::Replace(terms(1, 1)))
            .await,
        Err(Error::Conflict)
    );
    // The game refused the end, so staff can still lift what it holds.
    db.answered(ended, "REJECTED", "INTERNAL_NON_RETRYABLE", 1)
        .await?;
    db.change(staff, (ended, 1), REVOKE).await?;
    let commands = db.commands().await?;
    let last = commands.last().ok_or("revoke")?;
    assert_eq!(last["intent"], "REVOKE");
    assert_eq!(last["prior_decision_revision"], 1);
    // The same when it refused to lift the ban.
    assert_eq!(
        db.change(staff, (ended, 2), REVOKE).await,
        Err(Error::Conflict)
    );
    db.answered(ended, "REJECTED", "INTERNAL_NON_RETRYABLE", 1)
        .await?;
    db.change(staff, (ended, 2), REVOKE).await?;
    assert_eq!(db.state(ended).await?, ("REVOKED".into(), 3));
    let commands = db.commands().await?;
    let last = commands.last().ok_or("second revoke")?;
    assert_eq!(last["intent"], "REVOKE");
    assert_eq!(last["prior_decision_revision"], 1);
    db.close().await
}

#[tokio::test]
async fn an_unknown_reported_revision_does_not_stop_other_expiries() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let staff = db.ready().await?;
    let odd = db.issue(staff, V4, terms(1, 1)).await?;
    let plain = db.issue(staff, V6, terms(1, 1)).await?;
    db.answered(odd, "REJECTED", "INTERNAL_NON_RETRYABLE", 7)
        .await?;
    db.end(odd).await?;
    db.end(plain).await?;
    assert_eq!(store::expire_due(&db.pool, 10).await?, 2);
    assert_eq!(db.state(odd).await?, ("EXPIRED".into(), 1));
    assert_eq!(db.state(plain).await?, ("EXPIRED".into(), 1));
    let commands = db.commands().await?;
    assert_eq!(commands.len(), 3);
    let last = commands.last().ok_or("expiry")?;
    assert_eq!(last["intent"], "EXPIRE");
    assert_eq!(last["sanction_stream_id"], plain.to_string());
    db.close().await
}

#[tokio::test]
async fn an_ended_ban_does_not_block_a_new_one() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let staff = db.ready().await?;
    let old = db.issue(staff, V4, terms(1, 1)).await?;
    db.end(old).await?;
    let new = db.issue(staff, V4, terms(1, 1)).await?;
    assert_eq!(db.state(old).await?.0, "EXPIRED");
    assert_eq!(db.state(new).await?.0, "ACTIVE");
    let intents: Vec<_> = db
        .commands()
        .await?
        .iter()
        .map(|command| command["intent"].clone())
        .collect();
    assert_eq!(intents, ["APPLY", "EXPIRE", "APPLY"]);
    db.close().await
}

#[tokio::test]
async fn a_refused_ban_is_closed_without_telling_the_game() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let staff = db.ready().await?;
    let stream = db.issue(staff, V4, terms(1, 1)).await?;
    db.answered(stream, "REJECTED", "UNSUPPORTED", 0).await?;
    assert_eq!(
        db.change(staff, (stream, 1), Change::Replace(terms(2, 1)))
            .await,
        Err(Error::NotHeld)
    );
    db.change(staff, (stream, 1), REVOKE).await?;
    assert_eq!(db.state(stream).await?.0, "REVOKED");
    assert_eq!(db.commands().await?.len(), 1);
    // A refused change leaves the earlier terms in force, so the next one names them.
    let stream = db.issue(staff, V6, terms(1, 1)).await?;
    db.change(staff, (stream, 1), Change::Replace(terms(2, 1)))
        .await?;
    db.answered(stream, "REJECTED", "STALE_REVISION", 1).await?;
    db.change(staff, (stream, 2), REVOKE).await?;
    let commands = db.commands().await?;
    let last = commands.last().ok_or("revoke")?;
    assert_eq!(last["decision_revision"], 3);
    assert_eq!(last["prior_decision_revision"], 1);
    db.close().await
}

#[tokio::test]
async fn the_journal_and_the_address_cannot_be_rewritten() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let staff = db.ready().await?;
    db.issue(staff, V4, terms(1, 1)).await?;
    for statement in [
        "UPDATE ip_ban_commands SET intent='REVOKE'",
        "DELETE FROM ip_ban_commands",
        "UPDATE ip_bans SET source_address='192.0.2.18'",
        "DELETE FROM ip_bans",
    ] {
        assert!(
            sqlx::query(statement).execute(&db.pool).await.is_err(),
            "{statement}"
        );
    }
    db.close().await
}

fn page_app(pool: &PgPool, flag: &'static str) -> TestResult<Router> {
    let routes = configured_router_from(pool.clone(), &move |key| {
        Some(match key {
            FLAG => flag.to_owned(),
            "OTERYN_ADMIN_PANEL" | "OTERYN_ADMIN_CONSOLE" => "true".into(),
            "OTERYN_ADMIN_HOST" => "staff.test".into(),
            "OTERYN_MFA_KEY" => "13".repeat(32),
            _ => return None,
        })
    })
    .map_err(|error| error.to_string())?;
    Ok(routes
        .layer(Extension(ConnectInfo(SocketAddr::from((
            [127, 0, 0, 1],
            12345,
        )))))
        .layer(Extension(RateLimiter::new(pool.clone()))))
}

async fn send(app: &Router, request: Request<Body>) -> TestResult<(StatusCode, String)> {
    let response = app.clone().oneshot(request).await?;
    let status = response.status();
    let body = to_bytes(response.into_body(), 1 << 20).await?;
    Ok((status, String::from_utf8(body.to_vec())?))
}

fn get(path: &str, cookie: &str) -> TestResult<Request<Body>> {
    Ok(Request::get(path)
        .header("host", "staff.test")
        .header("cookie", cookie)
        .body(Body::empty())?)
}

fn form(cookie: &str, csrf: &str, body: String) -> TestResult<Request<Body>> {
    Ok(Request::post(PAGE)
        .header("host", "staff.test")
        .header("cookie", cookie)
        .header("x-csrf-token", csrf)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body))?)
}

#[tokio::test]
async fn the_page_is_absent_while_the_flag_is_off() -> TestResult {
    let pool = PgPoolOptions::new().connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")?;
    let app = page_app(&pool, "false")?;
    for path in [PAGE, "/pl/admin/console/ip-bans"] {
        assert_eq!(send(&app, get(path, "")?).await?.0, StatusCode::NOT_FOUND);
    }
    Ok(())
}

#[tokio::test]
async fn staff_use_the_page_from_step_up_to_the_list() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let app = page_app(&db.pool, "true")?;
    let (staff, cookie) = db.staff(Some("game_master_senior")).await?;
    for (path, warning) in [
        (PAGE, "blocks nobody until the game server confirms it"),
        (
            "/pl/admin/console/ip-bans",
            crate::console::text("pl", "ip-ban-not-enforced").as_str(),
        ),
    ] {
        let (status, html) = send(&app, get(path, &cookie)?).await?;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(html.contains(warning), "{path}");
        assert!(html.contains("ip-bans/step-up") && !html.contains("name=\"address\""));
    }
    db.step_up(staff).await?;
    let (_, html) = send(&app, get(PAGE, &cookie)?).await?;
    assert!(html.contains("name=\"address\""));
    let csrf = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .ok_or("csrf")?
        .to_owned();
    let issue =
        |address: &str| format!("action=issue&address={address}&days=7&reason_code=1&note=case+41");
    let (status, html) = send(&app, form(&cookie, &csrf, issue("192.0.2.0%2F24"))?).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!html.contains("192.0.2"), "a refusal repeats no address");
    let (status, _) = send(&app, form(&cookie, "wrong", issue(V4))?).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(&app, form(&cookie, &csrf, issue(V4))?).await?;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let (status, html) = send(&app, form(&cookie, &csrf, issue(V4))?).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(!html.contains(V4));
    let (_, html) = send(&app, get(PAGE, &cookie)?).await?;
    assert!(html.contains(V4) && html.contains("Not confirmed yet"));
    let (stream, revision): (Uuid, i64) =
        sqlx::query_as("SELECT sanction_stream_id,decision_revision FROM ip_bans")
            .fetch_one(&db.pool)
            .await?;
    let revoke =
        format!("action=revoke&ban={stream}&revision={revision}&days=7&reason_code=7&note=case+42");
    let (status, _) = send(&app, form(&cookie, &csrf, revoke)?).await?;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(db.state(stream).await?.0, "REVOKED");

    // Seeing the list is not the right to change it.
    let (viewer, viewer_cookie) = db.staff(Some("game_operator")).await?;
    db.step_up(viewer).await?;
    let (status, html) = send(&app, get(PAGE, &viewer_cookie)?).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(!html.contains("name=\"address\""));
    // Nor the right to read the address, the note or who decided.
    assert!(html.contains(&stream.to_string()) && html.contains("Address hidden"));
    for private in [V4, "case 4", &staff.account.to_string()] {
        assert!(!html.contains(private));
    }
    let (_, html) = send(&app, get(PAGE, &cookie)?).await?;
    for private in [V4, "case 42", &staff.account.to_string()] {
        assert!(html.contains(private));
    }
    let (_, outsider) = db.staff(None).await?;
    let (status, _) = send(&app, get(PAGE, &outsider)?).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    db.close().await
}

#[test]
fn both_languages_name_every_reason() {
    for (_, key) in REASONS {
        for lang in ["en", "pl"] {
            let text = crate::console::text(lang, key);
            assert!(
                !text.is_empty() && !text.contains("ip-ban-"),
                "{lang} {key}"
            );
        }
    }
}
