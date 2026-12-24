#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error>>;
const ACCOUNT: &str = "019a0000-0000-7000-8000-00000000a001";
const SUSPENDED: &str = "019a0000-0000-7000-8000-00000000a002";
const STAFF: &str = "019a0000-0000-7000-8000-00000000a0f1";
const ON: Settings = Settings {
    enabled: true,
    ttl_seconds: Some(120),
    vocationless: false,
};

fn request(operation: &str, identity: &str) -> String {
    json!({
        "identityId": identity, "operationId": operation,
        "targetWorldId": "019a0000-0000-7000-8000-00000000e001",
        "requestedName": "Aldric Vale", "requestedSex": "Female",
        "requestedVocation": "Paladin",
        "profileRevision": "profile:1", "rulesetRevision": "ruleset:1",
        "contentRevision": "content:1", "starterTemplateRevision": "starter:1",
    })
    .to_string()
}

struct Database {
    pool: PgPool,
    admin: PgPool,
    schema: String,
}
impl Database {
    async fn new() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        let admin = PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await?;
        let schema = format!("bootstrap_cli_{}", Uuid::now_v7().simple());
        // Schema identifiers contain only a fixed prefix and generated UUID hex.
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let search_path = schema.clone();
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .after_connect(move |connection, _| {
                let sql = search_path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path', $1, false)")
                        .bind(sql)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        for (id, email, status) in [
            (ACCOUNT, "operator-cli@example.invalid", "active"),
            (SUSPENDED, "suspended-cli@example.invalid", "suspended"),
            (STAFF, "staff-cli@example.invalid", "active"),
        ] {
            sqlx::query("INSERT INTO accounts (id, email, email_verified_at, password_hash, status, locale) VALUES ($1::uuid, $2, now(), 'x', $3, 'en')")
                .bind(id)
                .bind(email)
                .bind(status)
                .execute(&pool)
                .await?;
        }
        // The built-in senior game master role holds game.player.manage.
        sqlx::query("INSERT INTO account_roles (account_id, role_id) SELECT $1::uuid, id FROM roles WHERE key='game_master_senior'")
            .bind(STAFF)
            .execute(&pool)
            .await?;
        Ok(Some(Self {
            pool,
            admin,
            schema,
        }))
    }
    async fn counts(&self) -> Result<(i64, i64), sqlx::Error> {
        sqlx::query_as("SELECT (SELECT count(*) FROM character_bootstrap_intents), (SELECT count(*) FROM audit_log WHERE action='character.bootstrap_intent.issued')")
            .fetch_one(&self.pool)
            .await
    }
    async fn close(self) -> TestResult {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
        self.admin.close().await;
        Ok(())
    }
}

#[test]
fn arguments_and_exit_codes_are_distinct() {
    let words = |list: &[&str]| list.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>();
    let command = |source, actor: Option<&str>| Command {
        source,
        actor: actor.map(str::to_owned),
    };
    assert_eq!(
        parse_args(&words(&["issue"])),
        Ok(command(Source::Stdin, None))
    );
    assert_eq!(
        parse_args(&words(&["issue", "--actor", STAFF])),
        Ok(command(Source::Stdin, Some(STAFF)))
    );
    let file = || Source::File(PathBuf::from("req.json"));
    assert_eq!(
        parse_args(&words(&["issue", "--input", "req.json"])),
        Ok(command(file(), None))
    );
    for order in [
        words(&["issue", "--actor", STAFF, "--input", "req.json"]),
        words(&["issue", "--input", "req.json", "--actor", STAFF]),
    ] {
        assert_eq!(parse_args(&order), Ok(command(file(), Some(STAFF))));
    }
    for bad_args in [
        words(&[]),
        words(&["read"]),
        words(&["issue", "--input"]),
        words(&["issue", "--input", ""]),
        words(&["issue", "--file", "x"]),
        words(&["issue", "--input", "a", "b"]),
        words(&["issue", "--actor"]),
        words(&["issue", "--actor", STAFF, "--actor", STAFF]),
        words(&["issue", "--input", "a", "--input", "b"]),
        words(&["issue", "--actor", STAFF, "extra"]),
    ] {
        assert_eq!(parse_args(&bad_args).map_err(|e| e.code()), Err(2));
    }
    let codes = [
        CliError::BadInput(String::new()).code(),
        CliError::Conflict.code(),
        CliError::Unavailable("x").code(),
    ];
    assert_eq!(codes, [2, 3, 4]);
    assert_eq!(
        CliError::from(IssueError::Db),
        CliError::Unavailable("database")
    );
    // The actor is a lower-case UUIDv7 and is required.
    assert!(actor(Some(STAFF)).is_ok());
    for refused in [
        None,
        Some(""),
        Some("staff"),
        Some("019A0000-0000-7000-8000-00000000A0F1"),
        Some("019a0000-0000-4000-8000-00000000a0f1"),
        Some("{019a0000-0000-7000-8000-00000000a0f1}"),
    ] {
        assert_eq!(actor(refused).map_err(|e| e.code()), Err(2), "{refused:?}");
    }
}

#[test]
fn flag_is_default_off_and_ttl_has_no_default() {
    for (enabled, ttl, expected) in [
        (None, Some("60"), None),
        (Some("1"), Some("60"), None),
        (Some("true"), None, None),
        (Some("true"), Some("0"), None),
        (Some("true"), Some("-5"), None),
        (Some("true"), Some("301"), None),
        (Some("true"), Some("060"), None),
        (Some("true"), Some("+60"), None),
        (Some("true"), Some("6O"), None),
        (Some("true"), Some("1"), Some(1)),
        (Some("true"), Some("300"), Some(300)),
    ] {
        let settings = Settings::from_values(enabled, ttl, false);
        assert_eq!(settings.ttl().ok(), expected, "{enabled:?} {ttl:?}");
        if expected.is_none() {
            assert_eq!(settings.ttl().map_err(|e| e.code()), Err(4));
        }
    }
}

#[test]
fn input_is_one_flat_object_of_string_fields() {
    let good = request("019a0000-0000-7000-8000-0000000c0001", ACCOUNT);
    let parsed = parse_input(good.as_bytes(), 60, false).unwrap();
    assert_eq!(parsed.identity_id, ACCOUNT);
    assert_eq!(parsed.ttl_seconds, 60);
    let mut pretty =
        serde_json::to_string_pretty(&serde_json::from_str::<serde_json::Value>(&good).unwrap())
            .unwrap();
    pretty.push('\n');
    assert_eq!(parse_input(pretty.as_bytes(), 60, false).unwrap(), parsed);

    let object: serde_json::Value = serde_json::from_str(&good).unwrap();
    let mut cases: Vec<String> = vec![
        String::new(),
        "[]".into(),
        "not json".into(),
        format!("{{\"identityId\":\"{ACCOUNT}\",\"identityId\":\"{ACCOUNT}\"}}"),
        "x".repeat(MAX_INPUT_BYTES + 1),
    ];
    for key in FIELDS {
        let mut missing = object.clone();
        missing.as_object_mut().unwrap().remove(key);
        cases.push(missing.to_string());
        let mut number = object.clone();
        number[key] = json!(1);
        cases.push(number.to_string());
        let mut nested = object.clone();
        nested[key] = json!({"x": "y"});
        cases.push(nested.to_string());
    }
    for extra in ["accountId", "ttlSeconds", "account_id"] {
        let mut more = object.clone();
        more[extra] = json!("x");
        cases.push(more.to_string());
    }
    for raw in cases {
        assert_eq!(
            parse_input(raw.as_bytes(), 60, false).map_err(|e| e.code()),
            Err(2),
            "{raw}"
        );
    }
}

#[test]
fn cli_requires_requested_vocation() {
    let mut object: serde_json::Value =
        serde_json::from_str(&request("019a0000-0000-7000-8000-0000000c0001", ACCOUNT)).unwrap();
    assert_eq!(
        parse_input(object.to_string().as_bytes(), 60, false)
            .unwrap()
            .requested_vocation
            .as_deref(),
        Some("Paladin")
    );
    object.as_object_mut().unwrap().remove("requestedVocation");
    let in_game = parse_input(object.to_string().as_bytes(), 60, true).unwrap();
    assert_eq!(in_game.requested_vocation, None);
    assert!(in_game.vocationless_enabled);
    assert_eq!(
        parse_input(object.to_string().as_bytes(), 60, false),
        Err(CliError::BadInput("requestedVocation is required".into()))
    );
    for value in [json!(null), json!(1), json!(true)] {
        object["requestedVocation"] = value;
        assert_eq!(
            parse_input(object.to_string().as_bytes(), 60, false),
            Err(CliError::BadInput(
                "requestedVocation must be a string".into()
            ))
        );
        assert!(parse_input(object.to_string().as_bytes(), 60, true).is_err());
    }
}

#[tokio::test]
async fn issues_replays_and_refuses_with_distinct_codes() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let operation = "019a0000-0000-7000-8000-0000000c0001";
    let raw = request(operation, ACCOUNT);

    // Disabled or unconfigured: unavailable before any read or write.
    for settings in [
        Settings::from_values(None, Some("60"), false),
        Settings::from_values(Some("true"), None, false),
    ] {
        assert_eq!(
            execute(&db.pool, settings, Some(STAFF), raw.as_bytes())
                .await
                .map_err(|e| e.code()),
            Err(4)
        );
    }

    let intent = execute(&db.pool, ON, Some(STAFF), raw.as_bytes()).await?;
    let wire = canonical::decode(intent.as_bytes(), 4096, 3)?;
    assert_eq!(
        wire.get("operation_id"),
        Some(&Value::String(operation.into()))
    );
    assert_eq!(wire.get("account_id"), Some(&Value::String(ACCOUNT.into())));
    assert_eq!(
        wire.get("requested_sex"),
        Some(&Value::String("Female".into()))
    );
    assert_eq!(
        wire.get("requested_vocation"),
        Some(&Value::String("Paladin".into()))
    );
    assert_eq!(canonical::encode(&wire)?, intent.as_bytes());
    // Exact retry: identical bytes, even with another configured TTL.
    let later = Settings::from_values(Some("true"), Some("5"), false);
    assert_eq!(
        execute(&db.pool, later, Some(STAFF), raw.as_bytes()).await?,
        intent
    );

    // Same operation, different binding: conflict.
    for changed in [
        raw.replace("Aldric Vale", "Other Name"),
        raw.replace("Paladin", "Druid"),
    ] {
        assert_eq!(
            execute(&db.pool, ON, Some(STAFF), changed.as_bytes()).await,
            Err(CliError::Conflict),
            "{changed}"
        );
    }
    // Inactive, unknown or malformed Identity and bad fields: bad input.
    for refused in [
        request("019a0000-0000-7000-8000-0000000c0002", SUSPENDED),
        request(
            "019a0000-0000-7000-8000-0000000c0003",
            "019a0000-0000-7000-8000-00000000dead",
        ),
        raw.replace("Female", "female"),
        raw.replace("Paladin", "paladin"),
        raw.replace("Paladin", "None"),
        raw.replace("Paladin", ""),
        raw.replace("profile:1", "-profile"),
    ] {
        assert_eq!(
            execute(&db.pool, ON, Some(STAFF), refused.as_bytes())
                .await
                .map_err(|e| e.code()),
            Err(2),
            "{refused}"
        );
    }
    // One intent and exactly one audit row: retries, conflicts and refusals add none.
    assert_eq!(db.counts().await?, (1, 1));
    let (actor_id, target, after): (Option<Uuid>, String, serde_json::Value) = sqlx::query_as(
        "SELECT actor, target, after FROM audit_log WHERE action='character.bootstrap_intent.issued'",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(actor_id, Some(Uuid::parse_str(STAFF)?));
    assert_eq!(target, operation);
    assert_eq!(after["identityId"], json!(ACCOUNT));
    assert_eq!(after["ttlSeconds"], json!(120));
    let digest =
        sqlx::query_scalar::<_, String>("SELECT intent_sha256 FROM character_bootstrap_intents")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(after["intentSha256"], json!(digest));
    assert!(!after.to_string().contains("Aldric") && !after.to_string().contains(&intent));

    // Errors carry no intent binding or configuration.
    let body = CliError::Unavailable("database").body().to_string();
    assert!(!body.contains("postgres") && !body.contains(ACCOUNT));
    db.close().await
}

#[tokio::test]
async fn missing_malformed_or_unknown_actor_issues_and_audits_nothing() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let raw = request("019a0000-0000-7000-8000-0000000c0011", ACCOUNT);
    for refused in [
        None,
        Some("not-a-uuid"),
        Some("019A0000-0000-7000-8000-00000000A0F1"),
        Some("019a0000-0000-4000-8000-00000000a0f1"),
        // Unknown, not active, or active without the staff permission.
        Some("019a0000-0000-7000-8000-00000000dead"),
        Some(SUSPENDED),
        Some(ACCOUNT),
    ] {
        assert_eq!(
            execute(&db.pool, ON, refused, raw.as_bytes())
                .await
                .map_err(|e| e.code()),
            Err(2),
            "{refused:?}"
        );
    }
    assert_eq!(db.counts().await?, (0, 0));
    // Disabled issuance stays unavailable whatever the actor.
    assert_eq!(
        execute(
            &db.pool,
            Settings::from_values(None, Some("60"), false),
            None,
            raw.as_bytes()
        )
        .await
        .map_err(|e| e.code()),
        Err(4)
    );
    db.close().await
}

/// A durable MFA-verified staff session, as the role writer now revalidates
/// it under the actor lock (mirrors `oteryn_admin::test_staff::proof`).
async fn staff_session_proof(
    pool: &PgPool,
    actor: Uuid,
) -> Result<oteryn_admin::rbac::SessionProof, sqlx::Error> {
    use sha2::{Digest, Sha256};
    let password: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1")
        .bind(actor)
        .fetch_one(pool)
        .await?;
    let grant = hex::encode(Sha256::digest(Uuid::now_v7().as_bytes()));
    let session = hex::encode(Sha256::digest(Uuid::now_v7().as_bytes()));
    let generation: Uuid = sqlx::query_scalar("INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,$2,true) ON CONFLICT(account_id) DO UPDATE SET confirmed=true RETURNING generation")
        .bind(actor).bind(Sha256::digest(Uuid::now_v7().as_bytes()).to_vec()).fetch_one(pool).await?;
    let grant_hash: [u8; 32] = Sha256::digest(grant.as_bytes()).into();
    let session_hash: [u8; 32] = Sha256::digest(session.as_bytes()).into();
    sqlx::query("INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at) VALUES($1,$2,$3,$4,'grant',clock_timestamp()+interval '1 hour')")
        .bind(grant_hash.as_slice()).bind(actor).bind(generation).bind(Sha256::digest(password.as_bytes()).to_vec()).execute(pool).await?;
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token,data,authorization_generation) SELECT $1,id,now()+interval '1 hour',now()+interval '1 day','staff-fixture',$2,jsonb_build_object('mfa_grant',$3::text),native_security_generation FROM accounts WHERE id=$4")
        .bind(session_hash.as_slice()).bind(hex::encode(Sha256::digest(Uuid::now_v7().as_bytes()))).bind(grant).bind(actor).execute(pool).await?;
    Ok(oteryn_admin::rbac::SessionProof {
        session_hash,
        grant_hash,
    })
}

struct RbacAccounts(PgPool);
impl oteryn_admin::rbac::AccountStateReader for RbacAccounts {
    async fn state(
        &self,
        account: Uuid,
    ) -> Result<oteryn_admin::rbac::AccountState, oteryn_admin::rbac::AccountStateUnavailable> {
        let mut connection = self
            .0
            .acquire()
            .await
            .map_err(|_| oteryn_admin::rbac::AccountStateUnavailable)?;
        self.state_in(&mut connection, account).await
    }
    async fn state_in(
        &self,
        connection: &mut sqlx::PgConnection,
        account: Uuid,
    ) -> Result<oteryn_admin::rbac::AccountState, oteryn_admin::rbac::AccountStateUnavailable> {
        use oteryn_admin::rbac::{AccountState, AccountStateUnavailable};
        let active: Option<bool> =
            sqlx::query_scalar("SELECT status='active' FROM accounts WHERE id=$1")
                .bind(account)
                .fetch_optional(connection)
                .await
                .map_err(|_| AccountStateUnavailable)?;
        Ok(if active == Some(true) {
            AccountState::Active
        } else {
            AccountState::Disabled
        })
    }
}

#[tokio::test]
async fn cw3_02_postgres_bootstrap_serializes_permission_revocation() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    use oteryn_admin::rbac::{Authorizer, Change, CheckContext};
    let started = std::time::Instant::now();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let manager = Uuid::parse_str(SUSPENDED)?;
    sqlx::query("UPDATE accounts SET status='active' WHERE id=$1")
        .bind(manager)
        .execute(&db.pool)
        .await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(manager).execute(&db.pool).await?;
    let role: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='game_master_senior'")
        .fetch_one(&db.pool)
        .await?;
    sqlx::query(
        "INSERT INTO character_bootstrap_intent_authority(id,last_source_revision) VALUES (1,'0')",
    )
    .execute(&db.pool)
    .await?;
    let mut blocker = db.pool.begin().await?;
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    sqlx::query("SELECT id FROM character_bootstrap_intent_authority WHERE id=1 FOR UPDATE")
        .execute(&mut *blocker)
        .await?;
    let pool = db.pool.clone();
    let issuance = tokio::spawn(async move {
        execute(
            &pool,
            ON,
            Some(STAFF),
            request(&Uuid::now_v7().to_string(), ACCOUNT).as_bytes(),
        )
        .await
    });
    // Observe the actual authority-row wait: authorization has already run.
    let issuance_pid = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let pid: Option<i32> = sqlx::query_scalar("SELECT pid FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)) AND query LIKE 'SELECT last_source_revision%'")
                .bind(blocker_pid).fetch_optional(&db.admin).await?;
            if let Some(pid) = pid { return Ok::<_, sqlx::Error>(pid); }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }).await??;
    let proof = staff_session_proof(&db.pool, manager).await?;
    let pool = db.pool.clone();
    let revocation = tokio::spawn(async move {
        let authorizer = Authorizer::new(pool.clone(), RbacAccounts(pool));
        let mut context = CheckContext::new(manager);
        context.mfa_verified = true;
        context.session_proof = Some(proof);
        authorizer
            .change(
                context,
                Uuid::now_v7(),
                Change::SetPermissions {
                    role,
                    permissions: &[],
                },
            )
            .await
    });
    // The role writer locks the role holder's account before it can reach the RBAC fence.
    let serialized = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if revocation.is_finished() {
                return Ok::<_, sqlx::Error>(false);
            }
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS(
                    SELECT 1 FROM pg_stat_activity
                    WHERE $1=ANY(pg_blocking_pids(pid))
                      AND query='SELECT id FROM accounts WHERE id=ANY($1) ORDER BY id FOR UPDATE'
                 ) AND EXISTS(
                    SELECT 1 FROM pg_locks WHERE pid=$1 AND locktype='advisory'
                      AND classid=0 AND objid=71010 AND objsubid=1
                      AND mode='ShareLock' AND granted
                 )",
            )
            .bind(issuance_pid)
            .fetch_one(&db.admin)
            .await?;
            if blocked {
                return Ok(true);
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await??;
    blocker.rollback().await?;
    issuance.await??;
    revocation.await??;
    assert!(
        serialized,
        "permission revocation committed ahead of already authorized issuance"
    );
    assert_eq!(db.counts().await?, (1, 1));
    assert!(
        execute(
            &db.pool,
            ON,
            Some(STAFF),
            request(&Uuid::now_v7().to_string(), ACCOUNT).as_bytes()
        )
        .await
        .is_err()
    );
    assert_eq!(db.counts().await?, (1, 1));
    db.close().await?;
    eprintln!(
        "cw3_02_postgres_bootstrap_serializes_permission_revocation duration={:?}",
        started.elapsed()
    );
    Ok(())
}
