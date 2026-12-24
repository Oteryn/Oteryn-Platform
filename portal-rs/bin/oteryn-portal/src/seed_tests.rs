#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use oteryn_internal_api::canonical::{self, Value as Wire};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct Database {
    pool: PgPool,
    admin: PgPool,
    schema: String,
    witness: tempfile::TempDir,
}
impl Database {
    async fn new() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        Self::with_isolation(None).await
    }

    async fn with_isolation(
        isolation: Option<&'static str>,
    ) -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        let admin = PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await?;
        let schema = format!("seed_{}", Uuid::now_v7().simple());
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
                        .execute(&mut *connection)
                        .await?;
                    if let Some(isolation) = isolation {
                        sqlx::query(
                            "SELECT set_config('default_transaction_isolation', $1, false)",
                        )
                        .bind(isolation)
                        .execute(connection)
                        .await?;
                    }
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        Ok(Some(Self {
            pool,
            admin,
            schema,
            witness: tempfile::tempdir()?,
        }))
    }
    fn settings(&self) -> Settings {
        Settings {
            witness_directory: Some(self.witness.path().to_path_buf()),
            key_purpose: None,
            mfa: Some(Mfa::new(self.pool.clone(), [7; 32])),
            testing_seed: Some(oteryn_store::premium::repository::TestingSeed::assume_testing()),
        }
    }
    async fn seed(&self, entity: &str, input: Value) -> Result<Value, SeedError> {
        execute(&self.pool, &self.settings(), entity, &input).await
    }
    /// Runs the command twice and requires the same output both times.
    async fn twice(&self, entity: &str, input: Value) -> Result<Value, Box<dyn std::error::Error>> {
        let first = self.seed(entity, input.clone()).await?;
        let second = self.seed(entity, input).await?;
        assert_eq!(first, second, "{entity} is not idempotent");
        Ok(first)
    }
    async fn count(&self, sql: &'static str) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar(sql).fetch_one(&self.pool).await
    }
    async fn close(self) -> TestResult {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
        self.admin.close().await;
        Ok(())
    }
}

#[tokio::test]
async fn query_catalog_seed_serializes_and_publishes_visibility_atomically() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(QUERY_CATALOG_FIXTURE);
    let seed = || seed_query_catalog_fixture(&db.pool, &root);
    let refuse_beta =
        "ALTER TABLE world_visibility ADD CONSTRAINT refuse_beta CHECK (key <> 'fixture.beta')";
    let remove_refusal = "ALTER TABLE world_visibility DROP CONSTRAINT refuse_beta";
    sqlx::query(refuse_beta).execute(&db.pool).await?;
    assert!(seed().await.is_err());
    for sql in [
        "SELECT count(*) FROM world_active_version WHERE version_id IS NOT NULL OR previous_version_id IS NOT NULL",
        "SELECT count(*) FROM world_versions",
        "SELECT count(*) FROM world_entities",
        "SELECT count(*) FROM world_visibility",
    ] {
        assert_eq!(db.count(sql).await?, 0, "{sql}");
    }
    sqlx::query(remove_refusal).execute(&db.pool).await?;

    let (first, second) = tokio::join!(seed(), seed());
    let version = first?;
    assert_eq!(version, second?);
    assert_eq!(db.count("SELECT count(*) FROM world_versions").await?, 1);
    let visible = "SELECT count(*) FROM world_visibility WHERE kind = 'Item'
                   AND key IN ('fixture.alpha', 'fixture.beta') AND allowed";
    assert_eq!(db.count(visible).await?, 2);
    let grant_timestamps = "SELECT updated_at::text FROM world_visibility ORDER BY kind, key";
    let before: Vec<String> = sqlx::query_scalar(grant_timestamps)
        .fetch_all(&db.pool)
        .await?;
    assert_eq!(seed().await?, version);
    let after: Vec<String> = sqlx::query_scalar(grant_timestamps)
        .fetch_all(&db.pool)
        .await?;
    assert_eq!(after, before);

    sqlx::query("DELETE FROM world_visibility")
        .execute(&db.pool)
        .await?;
    sqlx::query(refuse_beta).execute(&db.pool).await?;
    assert!(seed().await.is_err());
    assert_eq!(db.count(visible).await?, 0);

    sqlx::query(remove_refusal).execute(&db.pool).await?;
    assert_eq!(seed().await?, version);
    assert_eq!(db.count(visible).await?, 2);
    db.close().await
}

fn is_bad(result: Result<Value, SeedError>) -> bool {
    matches!(result, Err(SeedError::BadInput(_)))
}
fn is_conflict(result: Result<Value, SeedError>) -> bool {
    matches!(result, Err(SeedError::Conflict(_)))
}

const PASSWORD: &str = "correct horse battery";
const WORLD: &str = "019a0000-0000-7000-8000-00000000e001";

async fn account(db: &Database, email: &str) -> Result<String, Box<dyn std::error::Error>> {
    let out = db
        .seed("account", json!({"email": email, "password": PASSWORD}))
        .await?;
    Ok(out["accountId"].as_str().unwrap().to_owned())
}

#[tokio::test]
async fn account_is_idempotent_hashed_and_refuses_bad_input() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = "019a0000-0000-7000-8000-00000000a001";
    let input = json!({"email": "Player1@example.invalid", "password": PASSWORD, "accountId": id});
    let out = db.twice("account", input).await?;
    assert_eq!(
        out,
        json!({"entity": "account", "accountId": id, "email": "player1@example.invalid",
               "status": "active", "nativeSecurityGeneration": 1})
    );
    assert_eq!(db.count("SELECT count(*) FROM accounts").await?, 1);
    let hash: String = sqlx::query_scalar("SELECT password_hash FROM accounts")
        .fetch_one(&db.pool)
        .await?;
    assert!(hash.starts_with("$argon2id$") && oteryn_identity::password::verify(PASSWORD, &hash));
    // Without accountId the existing row is found by e-mail.
    let again = db
        .seed(
            "account",
            json!({"email": "player1@example.invalid", "password": PASSWORD}),
        )
        .await?;
    assert_eq!(again, out);
    // A generated id is UUIDv7.
    let generated = account(&db, "player2@example.invalid").await?;
    assert_eq!(Uuid::parse_str(&generated)?.get_version_num(), 7);

    assert!(is_conflict(
        db.seed(
            "account",
            json!({"email": "player1@example.invalid", "password": "another password"})
        )
        .await
    ));
    assert!(is_conflict(
        db.seed(
            "account",
            json!({"email": "player1@example.invalid", "password": PASSWORD,
                                   "accountId": "019a0000-0000-7000-8000-00000000a002"})
        )
        .await
    ));
    assert!(is_conflict(
        db.seed(
            "account",
            json!({"email": "player3@example.invalid", "password": PASSWORD, "accountId": id})
        )
        .await
    ));
    for input in [
        json!({"email": "player@example.com", "password": PASSWORD}),
        json!({"email": "@example.invalid", "password": PASSWORD}),
        json!({"email": "a b@example.invalid", "password": PASSWORD}),
        json!({"email": "short@example.invalid", "password": "short"}),
        json!({"email": "x@example.invalid", "password": PASSWORD, "accountId": "5f0c6a52-2f8e-4c39-9a4d-0d3a1d0f0b11"}),
        json!({"email": "x@example.invalid", "password": PASSWORD, "admin": true}),
        json!({"email": "x@example.invalid", "password": PASSWORD, "locale": "de"}),
        json!({"password": PASSWORD}),
        json!(["not", "an", "object"]),
    ] {
        assert!(is_bad(db.seed("account", input.clone()).await), "{input}");
    }
    assert_eq!(db.count("SELECT count(*) FROM accounts").await?, 2);
    db.close().await
}

#[tokio::test]
async fn concurrent_account_seeds_return_the_winning_account() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    for (email, id, password_differs) in [
        ("generated@example.invalid", None, false),
        (
            "explicit@example.invalid",
            Some("019a0000-0000-7000-8000-00000000a003"),
            false,
        ),
        ("conflicting@example.invalid", None, true),
    ] {
        let mut input = json!({"email": email, "password": PASSWORD});
        if let Some(id) = id {
            input["accountId"] = json!(id);
        }
        let mut replay = input.clone();
        replay["email"] = json!(email.to_ascii_uppercase());
        if password_differs {
            replay["password"] = json!("a different password");
        }

        // Let both commands finish their initial lookup before either can insert.
        let mut gate = db.pool.begin().await?;
        sqlx::query("LOCK TABLE accounts IN SHARE MODE")
            .execute(&mut *gate)
            .await?;
        let release = async {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    let waiting = db
                        .count(
                            "SELECT count(*) FROM pg_locks WHERE relation = 'accounts'::regclass \
                             AND mode = 'RowExclusiveLock' AND NOT granted",
                        )
                        .await?;
                    if waiting == 2 {
                        return Ok::<_, sqlx::Error>(());
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await??;
            gate.commit().await?;
            Ok::<_, Box<dyn std::error::Error>>(())
        };
        let (first, second, released) = tokio::join!(
            db.seed("account", input),
            db.seed("account", replay),
            release
        );
        released?;
        if password_differs {
            let error = SeedError::Conflict("account exists with a different password".into());
            assert!(
                matches!((&first, &second), (Ok(_), Err(err)) | (Err(err), Ok(_)) if *err == error)
            );
        } else {
            let first = first?;
            assert_eq!(first, second?);
            if let Some(id) = id {
                assert_eq!(first["accountId"], id);
            }
        }
    }
    assert_eq!(db.count("SELECT count(*) FROM accounts").await?, 3);
    db.close().await
}

#[tokio::test]
async fn world_and_native_client_are_idempotent_and_refuse_bad_input() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let out = db
        .twice(
            "world",
            json!({"worldId": WORLD, "slug": "entry", "name": "Entry", "region": "local",
                   "host": "127.0.0.1", "port": 7171}),
        )
        .await?;
    assert_eq!(out["worldId"], WORLD);
    assert_eq!(out["notStored"], json!(["host", "port", "slug"]));
    let row = sqlx::query("SELECT name, location FROM world_status")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(row.try_get::<String, _>("name")?, "Entry");
    assert_eq!(row.try_get::<String, _>("location")?, "local");
    // A rename is an upsert on the same id, never a second world.
    db.seed("world", json!({"worldId": WORLD, "name": "Entry Two"}))
        .await?;
    assert_eq!(db.count("SELECT count(*) FROM world_status").await?, 1);
    for input in [
        json!({"name": "Entry"}),
        json!({"worldId": "5f0c6a52-2f8e-4c39-9a4d-0d3a1d0f0b11", "name": "Entry"}),
        json!({"worldId": WORLD, "name": " "}),
        json!({"worldId": WORLD, "name": "Entry", "pvp": "open"}),
        json!({"worldId": WORLD, "name": 7}),
    ] {
        assert!(is_bad(db.seed("world", input.clone()).await), "{input}");
    }

    let client = db.twice("oauth-native-client", json!({})).await?;
    assert_eq!(client["clientId"], DEFAULT_NATIVE_CLIENT);
    let explicit = "019a0000-0000-7000-8000-00000000c001";
    db.twice("oauth-native-client", json!({"clientId": explicit}))
        .await?;
    sqlx::query("UPDATE oauth_native_clients SET enabled=false")
        .execute(&db.pool)
        .await?;
    db.seed("oauth-native-client", json!({"clientId": explicit}))
        .await?;
    assert_eq!(
        db.count("SELECT count(*) FROM oauth_native_clients WHERE enabled AND first_party AND public_client AND native_ticket AND client_id='019a0000-0000-7000-8000-00000000c001'")
            .await?,
        1
    );
    assert_eq!(
        db.count("SELECT count(*) FROM oauth_native_clients")
            .await?,
        2
    );
    assert!(is_bad(
        db.seed("oauth-native-client", json!({"clientId": "client"}))
            .await
    ));
    assert!(is_bad(
        db.seed("oauth-native-client", json!({"secret": "x"})).await
    ));
    db.close().await
}

const FRESH_KEY: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
const RECOVERY_KEY: &str = "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c";

#[tokio::test]
async fn signing_trust_publishes_both_scopes_once() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let fresh = db
        .twice(
            "signing-trust",
            json!({"purpose": "fresh_admission", "keyId": "fresh-1", "publicKeyHex": FRESH_KEY}),
        )
        .await?;
    assert_eq!(fresh["issuer"], keys::ISSUER);
    assert_eq!(fresh["profile"], keys::PROFILE);
    assert_eq!(fresh["issuerRevision"], 1);
    assert_eq!(
        fresh["publicKey"],
        URL_SAFE_NO_PAD.encode(hex32(FRESH_KEY).unwrap())
    );
    let recovery = db
        .twice(
            "signing-trust",
            json!({"issuer": RECOVERY_ISSUER, "purpose": RECOVERY_PURPOSE,
                   "keyId": "recovery-1", "publicKeyHex": RECOVERY_KEY}),
        )
        .await?;
    assert_eq!(recovery["profile"], RECOVERY_PROFILE);
    assert_eq!(recovery["issuerRevision"], 1);
    assert_eq!(
        db.count("SELECT count(*) FROM native_game_signing_trust_key_versions")
            .await?,
        2
    );
    assert_eq!(
        db.count("SELECT count(*) FROM native_game_signing_trust_profiles")
            .await?,
        2
    );
    // The retained witness equals the relational revision for each scope.
    for (issuer, profile, purpose) in [
        (keys::ISSUER, keys::PROFILE, "fresh_admission"),
        (RECOVERY_ISSUER, RECOVERY_PROFILE, RECOVERY_PURPOSE),
    ] {
        let namespace = trust_state_namespace(issuer, profile, purpose).unwrap();
        let witness = Witness::lock(db.witness.path(), &namespace).unwrap();
        assert_eq!(witness.floor(&namespace).unwrap(), Some(1));
    }

    // A kid keeps its key, a key keeps its kid, and a kid stays in one scope.
    assert!(is_conflict(
        db.seed(
            "signing-trust",
            json!({"purpose": "fresh_admission", "keyId": "fresh-1", "publicKeyHex": RECOVERY_KEY})
        )
        .await
    ));
    assert!(is_conflict(
        db.seed(
            "signing-trust",
            json!({"issuer": RECOVERY_ISSUER, "purpose": RECOVERY_PURPOSE,
                                         "keyId": "fresh-1", "publicKeyHex": FRESH_KEY})
        )
        .await
    ));
    assert!(is_conflict(
        db.seed(
            "signing-trust",
            json!({"issuer": RECOVERY_ISSUER, "purpose": RECOVERY_PURPOSE,
                                         "keyId": "recovery-2", "publicKeyHex": RECOVERY_KEY})
        )
        .await
    ));
    for input in [
        json!({"purpose": "fresh_admission", "keyId": "k", "publicKeyHex": "abcd"}),
        json!({"purpose": "fresh_admission", "keyId": "k", "publicKeyHex": FRESH_KEY.replace('d', "g")}),
        json!({"purpose": "fresh_admission", "keyId": "bad kid", "publicKeyHex": FRESH_KEY}),
        json!({"issuer": "urn:other", "purpose": "x", "keyId": "k", "publicKeyHex": FRESH_KEY}),
        json!({"issuer": RECOVERY_ISSUER, "purpose": "fresh_admission", "keyId": "k", "publicKeyHex": FRESH_KEY}),
        json!({"purpose": "fresh_admission", "keyId": "k", "publicKeyHex": FRESH_KEY, "privateKey": "x"}),
    ] {
        assert!(
            is_bad(db.seed("signing-trust", input.clone()).await),
            "{input}"
        );
    }
    let unconfigured = execute(
        &db.pool,
        &Settings::default(),
        "signing-trust",
        &json!({"purpose": "fresh_admission", "keyId": "fresh-1", "publicKeyHex": FRESH_KEY}),
    )
    .await;
    assert!(matches!(unconfigured, Err(SeedError::Unavailable(_))));
    db.close().await
}

#[tokio::test]
async fn bootstrap_intent_is_issued_once_and_readable() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let account = account(&db, "bootstrap@example.invalid").await?;
    let operation = "019a0000-0000-7000-8000-0000000b0001";
    let input = json!({
        "accountId": account, "operationId": operation, "targetWorldId": WORLD,
        "requestedName": "Aldric Vale", "requestedSex": "Female",
        "requestedVocation": "Druid",
        "profileRevision": "profile:1", "rulesetRevision": "ruleset:1",
        "contentRevision": "content:1", "starterTemplateRevision": "starter:1",
    });
    let out = db.twice("bootstrap-intent", input.clone()).await?;
    assert_eq!(out["operationId"], operation);
    assert_eq!(out["sourceRevision"], "1");
    let issued: i64 = out["issuedAtSource"].as_str().unwrap().parse()?;
    let expires: i64 = out["expiresAtSource"].as_str().unwrap().parse()?;
    assert_eq!(expires - issued, 300);
    assert_eq!(
        db.count("SELECT count(*) FROM character_bootstrap_intents")
            .await?,
        1
    );

    // The internal read route's own reader accepts the stored intent byte for byte.
    let reader = oteryn_characters::bootstrap::Reader::new(
        db.pool.clone(),
        oteryn_characters::bootstrap::Settings { enabled: true },
        std::sync::Arc::new(oteryn_characters::overview::Accounts(db.pool.clone())),
    );
    let raw = reader.current(4, operation, issued).await?;
    assert_eq!(
        hex::encode(Sha256::digest(&raw)),
        out["intentSha256"].as_str().unwrap()
    );
    let stored = canonical::decode(&raw, 4096, 3)?;
    assert_eq!(
        stored.get("requested_sex"),
        Some(&Wire::String("Female".into()))
    );
    assert_eq!(
        stored.get("requested_vocation"),
        Some(&Wire::String("Druid".into()))
    );

    // A second operation advances the issuer revision.
    let mut next = input.clone();
    next["operationId"] = json!("019a0000-0000-7000-8000-0000000b0002");
    next["ttlSeconds"] = json!(60);
    let second = db.seed("bootstrap-intent", next).await?;
    assert_eq!(second["sourceRevision"], "2");

    for (key, value) in [
        ("requestedName", json!("Other Name")),
        ("requestedVocation", json!("Monk")),
    ] {
        let mut changed = input.clone();
        changed[key] = value;
        assert!(
            is_conflict(db.seed("bootstrap-intent", changed).await),
            "{key}"
        );
    }
    let mut missing = input.clone();
    missing["operationId"] = json!("019a0000-0000-7000-8000-0000000b0003");
    missing.as_object_mut().unwrap().remove("requestedVocation");
    assert!(is_bad(db.seed("bootstrap-intent", missing).await));
    for (key, value) in [
        ("requestedSex", json!("female")),
        ("requestedVocation", json!("knight")),
        ("requestedVocation", json!("None")),
        ("requestedVocation", json!("")),
        ("requestedVocation", json!(1)),
        ("requestedName", json!("Al1")),
        ("requestedName", json!("A")),
        ("requestedName", json!("Two  Spaces")),
        ("accountId", json!("019a0000-0000-7000-8000-00000000dead")),
        ("operationId", json!("not-a-uuid")),
        ("profileRevision", json!(":leading")),
        ("ttlSeconds", json!(301)),
        ("ttlSeconds", json!(0)),
        ("extra", json!(1)),
    ] {
        let mut bad_input = input.clone();
        bad_input["operationId"] = json!("019a0000-0000-7000-8000-0000000b0003");
        bad_input[key] = value;
        assert!(
            is_bad(db.seed("bootstrap-intent", bad_input).await),
            "{key}"
        );
    }
    assert_eq!(
        db.count("SELECT count(*) FROM character_bootstrap_intents")
            .await?,
        2
    );
    // The testing seed needs no actor and writes no operator audit row.
    assert_eq!(
        db.count("SELECT count(*) FROM audit_log WHERE action='character.bootstrap_intent.issued'")
            .await?,
        0
    );
    db.close().await
}

#[tokio::test]
async fn account_mfa_enrols_once_and_the_secret_logs_in() -> TestResult {
    use totp_rs::{Builder, Secret};
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let account = account(&db, "mfa@example.invalid").await?;
    let id = Uuid::parse_str(&account)?;
    let input = json!({"accountId": account, "password": PASSWORD});

    for (key, value) in [
        ("password", json!("wrong horse battery")),
        ("accountId", json!("019a0000-0000-7000-8000-00000000dead")),
        ("accountId", json!("not-a-uuid")),
        ("extra", json!(1)),
    ] {
        let mut bad_input = input.clone();
        bad_input[key] = value;
        assert!(is_bad(db.seed("account-mfa", bad_input).await), "{key}");
    }
    let unconfigured = execute(&db.pool, &Settings::default(), "account-mfa", &input).await;
    assert!(matches!(unconfigured, Err(SeedError::Unavailable(_))));

    let out = db.seed("account-mfa", input.clone()).await?;
    assert_eq!(out["accountId"], account);
    assert_eq!(out["recoveryCodes"].as_array().unwrap().len(), 8);
    let mfa = db.settings().mfa.unwrap();
    assert!(mfa.enrolled(id).await?);
    let required: bool = sqlx::query_scalar("SELECT login_mfa_required FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    assert!(required);
    // The returned secret produces a code the portal accepts at the current step.
    let secret = Secret::try_from_base32(out["totpSecret"].as_str().unwrap())?;
    let code = Builder::new()
        .with_secret(secret)
        .build()?
        .generate_current()
        .to_string();
    assert!(mfa.verify_totp(id, &code).await?);

    // The secret exists only at enrolment: a rerun is a conflict, never a re-key.
    assert!(is_conflict(db.seed("account-mfa", input).await));
    db.close().await
}

#[tokio::test]
async fn staging_seed_provisions_staff_with_supplied_totp_and_an_unverified_player() -> TestResult {
    use totp_rs::{Builder, Secret};
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let staff = db
        .twice(
            "account",
            json!({
                "email": "staff-support@staging.invalid", "password": PASSWORD, "role": "support"
            }),
        )
        .await?;
    let id: Uuid = staff["accountId"].as_str().unwrap().parse()?;
    let roles: Vec<String> = sqlx::query_scalar(
        "SELECT r.key FROM account_roles a JOIN roles r ON r.id=a.role_id WHERE a.account_id=$1",
    )
    .bind(id)
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(roles, ["support"]);
    assert!(is_conflict(db.seed("account", json!({
        "email": "staff-support@staging.invalid", "password": PASSWORD, "role": "platform_admin"
    })).await));
    assert!(is_conflict(
        db.seed(
            "account",
            json!({
                "email": "staff-support@staging.invalid", "password": PASSWORD, "verified": false
            })
        )
        .await
    ));

    let raw = vec![0xaf; 20];
    let encoded = Secret::from(raw.as_slice()).to_base32();
    let result = db
        .seed(
            "account-mfa",
            json!({
                "accountId": id, "password": PASSWORD, "totpSecret": encoded
            }),
        )
        .await?;
    assert_eq!(result, json!({"entity": "account-mfa", "accountId": id}));
    let code = Builder::new()
        .with_secret(raw)
        .build()?
        .generate_current()
        .to_string();
    assert!(db.settings().mfa.unwrap().verify_totp(id, &code).await?);

    db.twice(
        "account",
        json!({
            "email": "player-new@staging.invalid", "password": PASSWORD, "verified": false
        }),
    )
    .await?;
    assert_eq!(db.count(
        "SELECT count(*) FROM accounts WHERE email='player-new@staging.invalid' AND email_verified_at IS NULL"
    ).await?, 1);
    db.close().await
}

#[tokio::test]
async fn every_seed_action_refuses_outside_testing() -> TestResult {
    for args in [
        ["channel-directory".to_owned(), "{}".to_owned()],
        [
            "account-mfa".to_owned(),
            r#"{"accountId":"019a0000-0000-7000-8000-00000000a001","password":"x"}"#.to_owned(),
        ],
        [
            "store-catalog".to_owned(),
            r#"{"file":"/nonexistent/catalogue.json"}"#.to_owned(),
        ],
        [
            "coin-credit".to_owned(),
            r#"{"accountId":"019a0000-0000-7000-8000-00000000a001","amount":25,"operationId":"019a0000-0000-7000-8000-0000000c0001"}"#.to_owned(),
        ],
        [
            "loyalty".to_owned(),
            r#"{"accountId":"019a0000-0000-7000-8000-00000000a001","premiumDays":7}"#.to_owned(),
        ],
    ] {
        for environment in [
            None,
            Some("production"),
            Some("preproduction"),
            Some("preprod"),
            Some("Testing"),
        ] {
            assert_eq!(
                run_in(environment, &args).await,
                Err(SeedError::Unavailable(
                    "seed runs only with OTERYN_ENV=testing"
                ))
            );
        }
    }
    Ok(())
}

const CHANNEL: &str = "019a0000-0000-7000-8000-00000000c001";

#[test]
fn channel_directory_accepts_valid_metadata_and_explicit_clear() -> TestResult {
    let name = "é".repeat(48);
    let region = "é".repeat(16);
    for pvp_type in ["OPTIONAL_PVP", "OPEN_PVP"] {
        let input = json!({"name": name, "pvpType": pvp_type, "region": region});
        assert_eq!(
            directory_metadata(&Args::new(&input)?)?,
            (Some(name.as_str()), Some(pvp_type), Some(region.as_str()))
        );
    }
    let clear = json!({"name": null, "pvpType": null, "region": null});
    assert_eq!(directory_metadata(&Args::new(&clear)?)?, (None, None, None));
    Ok(())
}

#[test]
fn channel_directory_refuses_invalid_and_partial_metadata() -> TestResult {
    let valid = json!({"name": "Entry", "pvpType": "OPEN_PVP", "region": "local"});
    for (key, value) in [
        ("name", json!("")),
        ("name", json!("é".repeat(49))),
        ("name", json!("Entry\n")),
        ("name", json!("Entry\0")),
        ("pvpType", json!("open_pvp")),
        ("pvpType", json!(true)),
        ("region", json!("")),
        ("region", json!("é".repeat(17))),
        ("region", json!("local\u{0085}")),
        ("region", Value::Null),
    ] {
        let mut input = valid.clone();
        input[key] = value;
        assert!(matches!(
            directory_metadata(&Args::new(&input)?),
            Err(SeedError::BadInput(reason)) if reason.starts_with(key)
        ));
    }
    for input in [json!({"name": null, "region": null}), json!({})] {
        assert!(matches!(
            directory_metadata(&Args::new(&input)?),
            Err(SeedError::BadInput(_))
        ));
    }
    Ok(())
}

#[tokio::test]
async fn channel_directory_sets_and_clears_stored_metadata() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    db.seed("world", json!({"worldId": WORLD, "name": "Entry"}))
        .await?;
    let epoch = "SELECT revision FROM client_directory_epoch WHERE id=1";
    let before = db.count(epoch).await?;
    let read = "SELECT jsonb_build_object('name', directory_name, 'pvpType', directory_pvp_type, \
                'region', directory_region) FROM game_channels WHERE world_id=$1 AND channel_id=$2";
    let world = Uuid::parse_str(WORLD)?;
    let channel = Uuid::parse_str(CHANNEL)?;

    for (epoch_delta, metadata) in [
        (
            1,
            json!({"name": "Entry One", "pvpType": "OPEN_PVP", "region": "local"}),
        ),
        (2, json!({"name": null, "pvpType": null, "region": null})),
    ] {
        let mut input = metadata.clone();
        input["worldId"] = json!(WORLD);
        input["channelId"] = json!(CHANNEL);
        let output = db.twice("channel-directory", input.clone()).await?;
        input["entity"] = json!("channelDirectory");
        assert_eq!(output, input);
        let stored: Value = sqlx::query_scalar(read)
            .bind(world)
            .bind(channel)
            .fetch_one(&db.pool)
            .await?;
        assert_eq!(stored, metadata);
        assert_eq!(db.count(epoch).await?, before + epoch_delta);
    }

    db.close().await
}

#[tokio::test]
async fn channel_and_route_records_are_ensured_rotated_and_refused() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let scope = json!({"worldId": WORLD, "channelId": CHANNEL});
    // A channel of an unseeded world is refused before any row is written.
    assert!(is_bad(db.seed("channel", scope.clone()).await));
    assert_eq!(db.count("SELECT count(*) FROM game_channels").await?, 0);
    db.seed("world", json!({"worldId": WORLD, "name": "Entry"}))
        .await?;
    let channel = db.twice("channel", scope.clone()).await?;
    assert_eq!(channel["routeRevision"], Value::Null);
    assert_eq!(channel["nativeLoginEnabled"], false);
    let route = json!({"worldId": WORLD, "channelId": CHANNEL, "host": "127.0.0.1",
                       "port": 7172, "tlsServerName": "entry.game.e2e.oteryn.test", "version": 1});
    let out = db.twice("route", route.clone()).await?;
    let world = Uuid::parse_str(WORLD)?;
    let channel_id = Uuid::parse_str(CHANNEL)?;
    let expected = route_revision(
        1,
        world,
        channel_id,
        "127.0.0.1",
        7172,
        "entry.game.e2e.oteryn.test",
    )?;
    assert_eq!(out["routeRevision"], json!(expected));
    assert_eq!(out["nativeLoginEnabled"], true);
    // The stored record is the one the issuer recomputes and selects (§7.3).
    let stored: String = sqlx::query_scalar(
        "SELECT native_route_revision FROM game_channels WHERE native_login_enabled",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(stored, expected);
    // `channel` reads a routed channel back without changing it.
    assert_eq!(
        db.seed("channel", scope).await?["routeRevision"],
        json!(expected)
    );
    // The same version with other values, or a lower version, is a conflict.
    let mut moved = route.clone();
    moved["port"] = json!(7173);
    assert!(is_conflict(db.seed("route", moved.clone()).await));
    let mut disabled = route.clone();
    disabled["nativeLoginEnabled"] = json!(false);
    assert!(is_conflict(db.seed("route", disabled).await));
    // A higher version rotates the record and its revision.
    moved["version"] = json!(2);
    let rotated = db.twice("route", moved).await?;
    assert_ne!(rotated["routeRevision"], out["routeRevision"]);
    assert!(
        rotated["routeRevision"]
            .as_str()
            .unwrap()
            .starts_with("rt.2.")
    );
    assert!(is_conflict(db.seed("route", route.clone()).await));
    assert_eq!(db.count("SELECT count(*) FROM game_channels").await?, 1);
    for (key, value) in [
        ("host", json!("bad host")),
        ("host", json!("")),
        ("tlsServerName", json!("127.0.0.1")),
        ("port", json!(0)),
        ("port", json!(65536)),
        ("port", json!("7172")),
        ("version", json!(0)),
        ("version", json!(-1)),
        ("nativeLoginEnabled", json!("yes")),
        ("channelId", json!(WORLD)),
        ("channelId", json!("5f0c6a52-2f8e-4c39-9a4d-0d3a1d0f0b11")),
        ("revision", json!("rt.1.00")),
    ] {
        let mut input = route.clone();
        input[key] = value;
        assert!(is_bad(db.seed("route", input).await), "{key} was accepted");
    }
    db.close().await
}

#[tokio::test]
async fn not_applicable_and_unknown_entities_are_reported() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    assert!(matches!(
        db.seed("native-evidence", json!({})).await,
        Err(SeedError::NotApplicable(_))
    ));
    assert!(is_bad(db.seed("drop-database", json!({})).await));
    db.close().await
}

#[test]
fn hex_keys_decode_exactly() {
    assert_eq!(hex32(&"00".repeat(32)), Ok([0; 32]));
    assert_eq!(hex32(&"FF".repeat(32)), Ok([255; 32]));
    assert!(hex32(&"0".repeat(63)).is_err());
    assert!(hex32(&"zz".repeat(32)).is_err());
}

const CUSTODY_PURPOSE: &str = "fresh_admission";

fn custody_input(directory: &std::path::Path) -> Value {
    json!({"directory": directory.to_string_lossy(), "purpose": CUSTODY_PURPOSE})
}
fn mode(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777
}

#[tokio::test]
async fn signing_custody_is_created_once_and_signs_verifiable_grants() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let scratch = tempfile::tempdir()?;
    let directory = scratch.path().join("custody");
    let first = db
        .seed("signing-custody", custody_input(&directory))
        .await?;
    let custody = directory.join(CUSTODY_FILE);
    let wrapping = directory.join(WRAPPING_KEY_FILE);
    let witness = db.witness.path().to_string_lossy().into_owned();
    let key_id = first["keyId"].as_str().unwrap().to_owned();
    let public_key = first["publicKey"].as_str().unwrap().to_owned();
    assert!(key_id.starts_with("fresh-") && key_id.len() == 38);
    let path = |p: &std::path::Path| p.to_string_lossy().into_owned();
    let mut env = Map::new();
    env.insert(admission::KEY_CUSTODY_FILE.into(), json!(path(&custody)));
    env.insert(admission::KEY_WRAPPING_FILE.into(), json!(path(&wrapping)));
    env.insert(admission::KEY_PURPOSE.into(), json!(CUSTODY_PURPOSE));
    env.insert(admission::WITNESS_DIRECTORY.into(), json!(witness));
    assert_eq!(
        first,
        json!({"entity": "signing-custody", "issuer": keys::ISSUER, "profile": keys::PROFILE,
               "purpose": CUSTODY_PURPOSE, "keyId": key_id, "publicKey": public_key,
               "state": "active", "custodyFile": path(&custody),
               "wrappingKeyFile": path(&wrapping), "witnessDirectory": witness, "env": env})
    );
    // Owner-only files; the wrapping key is 32 raw bytes and never printed.
    assert_eq!(
        (mode(&directory), mode(&custody), mode(&wrapping)),
        (0o700, 0o600, 0o600)
    );
    let wrapping_key = std::fs::read(&wrapping)?;
    assert_eq!(wrapping_key.len(), 32);
    let printed = first.to_string();
    for encoded in [
        URL_SAFE_NO_PAD.encode(&wrapping_key),
        base64::engine::general_purpose::STANDARD.encode(&wrapping_key),
        wrapping_key.iter().map(|b| format!("{b:02x}")).collect(),
    ] {
        assert!(!printed.contains(&encoded));
    }
    // The published public key is the custody key, trusted in the §9.2 scope.
    let rows: Vec<(String, bool)> = sqlx::query_as(
        "SELECT public_key, trusted FROM native_game_signing_trust_key_versions WHERE key_id=$1",
    )
    .bind(&key_id)
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(rows, vec![(public_key.clone(), true)]);

    // A rerun reuses the Active key: same output, untouched custody, one row.
    let snapshot = std::fs::read(&custody)?;
    assert_eq!(
        db.seed("signing-custody", custody_input(&directory))
            .await?,
        first
    );
    let mut named = custody_input(&directory);
    named["keyId"] = json!(key_id);
    assert_eq!(db.seed("signing-custody", named.clone()).await?, first);
    assert_eq!(std::fs::read(&custody)?, snapshot);
    assert_eq!(std::fs::read(&wrapping)?, wrapping_key);
    assert_eq!(
        db.count("SELECT count(*) FROM native_game_signing_trust_key_versions")
            .await?,
        1
    );
    // Another key id is a conflict, never a rotation.
    named["keyId"] = json!("fresh-other-1");
    assert!(is_conflict(db.seed("signing-custody", named).await));
    assert_eq!(std::fs::read(&custody)?, snapshot);

    // Round trip: the issuer composed from the printed environment signs a
    // grant that verifies against the key the registry publishes.
    let mut vars: Vec<(String, String)> = env
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
        .collect();
    vars.push((admission::GRANTS_ENABLED.into(), "true".into()));
    vars.push(("OTERYN_ENV".into(), "testing".into()));
    let lookup = |key: &str| vars.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
    let issuance = admission::Issuance::configured(lookup);
    assert!(issuance.permitted());
    let signer = admission::configured_signer(db.pool.clone(), &issuance, lookup)?
        .expect("custody opens for the issuer");
    // The running issuer holds custody: a concurrent rerun cannot write it.
    assert!(matches!(
        db.seed("signing-custody", custody_input(&directory)).await,
        Err(SeedError::Unavailable(_))
    ));
    signer.prepare().await.map_err(|e| format!("{e:?}"))?;
    let now = database_now(&db.pool).await?;
    let token = signer
        .sign(br#"{"purpose":"fresh_entry"}"#, now + 20, now)
        .map_err(|e| format!("{e:?}"))?;
    let (input, signature) = token.rsplit_once('.').unwrap();
    let header = URL_SAFE_NO_PAD.decode(input.split('.').next().unwrap())?;
    assert_eq!(
        String::from_utf8(header)?,
        format!(r#"{{"alg":"Ed25519","kid":"{key_id}","typ":"oteryn-admission+jwt"}}"#)
    );
    let published: String = sqlx::query_scalar("SELECT public_key FROM native_game_signing_trust_key_versions WHERE key_id=$1 AND trusted ORDER BY key_revision DESC LIMIT 1")
        .bind(&key_id)
        .fetch_one(&db.pool)
        .await?;
    let published: [u8; 32] = URL_SAFE_NO_PAD.decode(published)?.try_into().unwrap();
    let signature = URL_SAFE_NO_PAD.decode(signature)?;
    assert_eq!(
        keys::verify(published, input.as_bytes(), &signature),
        Ok(())
    );
    let mut forged = input.as_bytes().to_vec();
    forged[0] ^= 1;
    assert!(keys::verify(published, &forged, &signature).is_err());
    drop(signer);
    db.close().await
}

#[tokio::test]
async fn signing_custody_refuses_bad_directories_and_input() -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    // Every refusal here happens before the database is touched.
    let pool = PgPoolOptions::new().connect_lazy("postgresql://localhost/unused")?;
    let scratch = tempfile::tempdir()?;
    let settings = Settings {
        witness_directory: Some(scratch.path().join("witness")),
        key_purpose: Some(CUSTODY_PURPOSE.into()),
        mfa: None,
        testing_seed: None,
    };
    let open = scratch.path().join("open");
    std::fs::create_dir(&open)?;
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755))?;
    let file = scratch.path().join("file");
    std::fs::write(&file, b"x")?;
    let link = scratch.path().join("link");
    std::os::unix::fs::symlink(scratch.path(), &link)?;
    for directory in [
        PathBuf::from("relative/custody"),
        open.clone(),
        file,
        link,
        scratch.path().join("missing/custody"),
    ] {
        let input = json!({"directory": directory.to_string_lossy()});
        let result = execute(&pool, &settings, "signing-custody", &input).await;
        assert!(is_bad(result), "{directory:?} was accepted");
    }
    assert_eq!(
        mode(&open),
        0o755,
        "an open directory is refused, not changed"
    );
    let fresh = scratch.path().join("fresh");
    for (key, value) in [
        ("purpose", json!("other_purpose")),
        ("keyId", json!("bad id")),
        ("keyId", json!("x".repeat(65))),
        ("directory", json!(7)),
        ("seed", json!("00")),
    ] {
        let mut input = json!({"directory": fresh.to_string_lossy()});
        input[key] = value;
        let result = execute(&pool, &settings, "signing-custody", &input).await;
        assert!(is_bad(result), "{key} was accepted");
    }
    assert!(!fresh.exists(), "refused input created nothing");
    // Without a configured purpose one must be given.
    let unset = Settings {
        key_purpose: None,
        ..settings.clone()
    };
    let input = json!({"directory": fresh.to_string_lossy()});
    assert!(is_bad(
        execute(&pool, &unset, "signing-custody", &input).await
    ));
    // Custody without its wrapping key is never re-wrapped with a new key.
    let orphan = scratch.path().join("orphan");
    std::fs::create_dir(&orphan)?;
    std::fs::set_permissions(&orphan, std::fs::Permissions::from_mode(0o700))?;
    std::fs::write(orphan.join(CUSTODY_FILE), b"sealed")?;
    let input = json!({"directory": orphan.to_string_lossy()});
    assert!(is_conflict(
        execute(&pool, &settings, "signing-custody", &input).await
    ));
    assert!(!orphan.join(WRAPPING_KEY_FILE).exists());
    Ok(())
}

#[tokio::test]
async fn signing_custody_runs_only_in_testing_or_preprod() -> TestResult {
    let args = [
        "signing-custody".to_owned(),
        r#"{"directory":"relative"}"#.to_owned(),
    ];
    let gate = Err(SeedError::Unavailable(
        "signing-custody runs only with OTERYN_ENV=testing or preprod",
    ));
    for environment in [
        None,
        Some("production"),
        Some("preproduction"),
        Some("Testing"),
    ] {
        assert_eq!(run_in(environment, &args).await, gate);
    }
    // preprod passes the gate and stops later, at configuration or input.
    assert_ne!(run_in(Some("preprod"), &args).await, gate);
    Ok(())
}

#[test]
fn native_client_registration_runs_only_in_testing_or_preprod() {
    for environment in [
        None,
        Some("production"),
        Some("preproduction"),
        Some("Testing"),
    ] {
        assert_eq!(
            check_seed_environment(environment, Some("oauth-native-client"), None),
            Err(SeedError::Unavailable(
                "oauth-native-client runs only with OTERYN_ENV=testing or preprod"
            ))
        );
    }
    for environment in ["testing", "preprod"] {
        assert_eq!(
            check_seed_environment(Some(environment), Some("oauth-native-client"), None),
            Ok(())
        );
    }
}

#[tokio::test]
async fn custody_deadline_bounds_locked_publication_and_releases_custody() -> TestResult {
    let started = std::time::Instant::now();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let scratch = tempfile::tempdir()?;
    let directory = scratch.path().join("custody");
    let input = custody_input(&directory);
    db.seed("signing-custody", input.clone()).await?;
    let mut blocker = db.pool.begin().await?;
    sqlx::query("SELECT id FROM native_game_signing_trust_profiles FOR UPDATE")
        .execute(&mut *blocker)
        .await?;
    let budget = std::time::Duration::from_millis(250);
    let activation_started = std::time::Instant::now();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        signing_custody_with_budget(&db.pool, &db.settings(), &Args::new(&input)?, budget),
    )
    .await?;
    assert_eq!(
        result,
        Err(SeedError::Unavailable(
            "signing custody publication timeout"
        ))
    );
    assert!(activation_started.elapsed() < std::time::Duration::from_secs(1));
    // Reopen before releasing the DB lock: cancellation must relinquish custody.
    let storage = keys::EncryptedFileStorage::from_key_file(
        directory.join(CUSTODY_FILE),
        &directory.join(WRAPPING_KEY_FILE),
    )?;
    drop(storage);
    blocker.rollback().await?;
    // A timed-out pooled connection must not leave a live SQL lock waiter.
    db.seed("signing-custody", input).await?;
    db.close().await?;
    eprintln!(
        "PG custody_deadline_bounds_locked_publication_and_releases_custody duration={:.3}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

#[tokio::test]
async fn custody_deadline_bounds_activation_and_validation_snapshots() -> TestResult {
    let started = std::time::Instant::now();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let scratch = tempfile::tempdir()?;
    db.seed(
        "signing-custody",
        custody_input(&scratch.path().join("custody")),
    )
    .await?;
    let mut blocker = db.pool.begin().await?;
    sqlx::query("SELECT id FROM native_game_signing_trust_profiles FOR UPDATE")
        .execute(&mut *blocker)
        .await?;
    for stage in [
        "signing custody activation snapshot timeout",
        "signing custody validation snapshot timeout",
    ] {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(250);
        let registry = PublicTrustRegistry::new(
            db.pool.clone(),
            keys::Settings {
                enabled: true,
                key_purpose: CUSTODY_PURPOSE.into(),
                clock_uncertainty_seconds: CUSTODY_CLOCK_UNCERTAINTY,
            },
            db.witness.path().to_path_buf(),
        )?
        .with_deadline(deadline);
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            activation_stage(deadline, stage, async {
                registry.snapshot().await.map_err(trust_error)
            }),
        )
        .await?;
        assert!(matches!(result, Err(SeedError::Unavailable(s)) if s == stage));
    }
    blocker.rollback().await?;
    db.close().await?;
    eprintln!(
        "PG custody_deadline_bounds_activation_and_validation_snapshots duration={:.3}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

#[tokio::test]
async fn custody_activation_stages_share_one_deadline() {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(100);
    activation_stage(deadline, "publication", async {
        tokio::time::sleep(std::time::Duration::from_millis(70)).await;
        Ok(())
    })
    .await
    .unwrap();
    let result = activation_stage(deadline, "final validation timeout", async {
        tokio::time::sleep(std::time::Duration::from_millis(70)).await;
        Ok(())
    })
    .await;
    assert_eq!(
        result,
        Err(SeedError::Unavailable("final validation timeout"))
    );
    // Ready futures must not bypass an already-expired overall deadline.
    assert_eq!(
        activation_stage(deadline, "expired stage timeout", async { Ok(()) }).await,
        Err(SeedError::Unavailable("expired stage timeout"))
    );
}

#[path = "seed_reconciliation_tests.rs"]
mod reconciliation;

#[path = "seed_commerce_tests.rs"]
mod commerce;

#[tokio::test]
async fn admission_key_lifecycle_refuses_production() {
    for action in ["stage", "activate", "retire", "revoke"] {
        let args = [
            "signing-key".to_owned(),
            json!({"action": action}).to_string(),
        ];
        assert_eq!(
            run_in(Some("production"), &args).await,
            Err(SeedError::Unavailable(
                "signing-key runs only with OTERYN_ENV=testing or preprod"
            ))
        );
    }
}

#[test]
fn admission_key_lifecycle_requires_explicit_enablement() {
    for environment in ["testing", "preprod"] {
        for flag in [None, Some("false"), Some("1")] {
            assert_eq!(
                check_seed_environment(Some(environment), Some("signing-key"), flag),
                Err(SeedError::Unavailable(
                    "signing-key requires PORTAL_NATIVE_ADMISSION_GRANTS_ENABLED=true"
                ))
            );
        }
        assert!(
            check_seed_environment(Some(environment), Some("signing-key"), Some("true")).is_ok()
        );
    }
    assert!(check_seed_environment(Some("production"), Some("signing-key"), Some("true")).is_err());
}

#[tokio::test]
async fn admission_key_lifecycle_resumes_rotation_and_terminal_revocation() -> TestResult {
    use keys::{EncryptedFileStorage, Keyring, SigningTrust};
    use std::time::Duration;

    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let scratch = tempfile::tempdir()?;
    let directory = scratch.path().join("custody");
    let mut provision = custody_input(&directory);
    provision["keyId"] = json!("current");
    let initial = db.seed("signing-custody", provision).await?;
    let vars = initial["env"].as_object().unwrap();
    let lookup = |key: &str| match key {
        admission::GRANTS_ENABLED => Some("true".to_owned()),
        "OTERYN_ENV" => Some("preprod".to_owned()),
        _ => vars.get(key)?.as_str().map(str::to_owned),
    };
    let issuance = admission::Issuance::configured(lookup);
    let open_signer = || admission::configured_signer(db.pool.clone(), &issuance, lookup);
    let input = |action: &str, kid: &str| {
        let mut input = custody_input(&directory);
        input["action"] = json!(action);
        input["keyId"] = json!(kid);
        input
    };

    let key_settings = keys::Settings {
        enabled: true,
        key_purpose: CUSTODY_PURPOSE.into(),
        clock_uncertainty_seconds: 5,
    };
    let registry = PublicTrustRegistry::new(
        db.pool.clone(),
        key_settings.clone(),
        db.witness.path().into(),
    )?;
    // Simulate interruption after persisting Next and before trust publication.
    let open_ring = || {
        let storage = EncryptedFileStorage::from_key_file(
            directory.join(CUSTODY_FILE),
            &directory.join(WRAPPING_KEY_FILE),
        )?;
        Keyring::open(key_settings.clone(), storage)
    };
    let mut ring = open_ring()?;
    let next = ring.generate_next("next")?;
    drop(ring);
    assert!(is_bad(
        db.seed("signing-key", input("unknown", "next")).await
    ));
    let staged = db.twice("signing-key", input("stage", "next")).await?;
    assert_eq!(staged["state"], "next");
    assert_eq!(staged["publicKey"], next.public_key);
    assert!(is_conflict(
        db.seed("signing-key", input("activate", "next")).await
    ));
    let retirement = input("retire", "current");
    let signer = open_signer()?.expect("issuer opens current custody");
    assert!(matches!(
        db.seed("signing-key", input("activate", "next")).await,
        Err(SeedError::Unavailable(_))
    ));
    let next_ready: i64 = sqlx::query_scalar(
        "SELECT ceil(extract(epoch FROM trusted_at))::bigint + 10
         FROM native_game_signing_trust_key_versions WHERE key_id = 'next'",
    )
    .fetch_one(&db.pool)
    .await?;
    let wait_for_db_time = async |boundary| {
        tokio::time::timeout(Duration::from_secs(120), async {
            while database_now(&db.pool).await? < boundary {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Ok::<(), SeedError>(())
        })
        .await??;
        Ok::<(), Box<dyn std::error::Error>>(())
    };
    wait_for_db_time(u64::try_from(next_ready)?).await?;
    signer.prepare().await?;
    let now = database_now(&db.pool).await?;
    let expiry = now + 12;
    let payload = |exp: u64| format!(r#"{{"exp":{exp},"purpose":"fresh_entry"}}"#);
    let token = signer
        .sign_async(payload(expiry).as_bytes(), expiry, now)
        .await?;
    let (old_input, _) = token.rsplit_once('.').unwrap();
    let header = |input: &str| -> Result<Value, Box<dyn std::error::Error>> {
        let bytes = URL_SAFE_NO_PAD.decode(input.split('.').next().unwrap())?;
        Ok(serde_json::from_slice(&bytes)?)
    };
    assert_eq!(header(old_input)?["kid"], "current");
    drop(signer);

    let active = db.twice("signing-key", input("activate", "next")).await?;
    assert_eq!(active["state"], "active");
    assert!(is_conflict(
        db.seed("signing-key", retirement.clone()).await
    ));
    let signer = open_signer()?.expect("issuer reopens rotated custody");
    signer.prepare().await?;
    let now = database_now(&db.pool).await?;
    assert!(
        signer.resign_async(old_input, expiry, now).await? == token,
        "re-signing changed the original grant"
    );
    let fresh = signer
        .sign_async(br#"{"purpose":"fresh_entry"}"#, now + 12, now)
        .await?;
    let (fresh_input, _) = fresh.rsplit_once('.').unwrap();
    assert_eq!(header(fresh_input)?["kid"], "next");
    drop(signer);

    // The issuer reserves expiries ahead in custody: retirement waits for the
    // reserved bound, never less than the grant needs and at most 60 s more.
    let boundary = open_ring()?.retire_after("current")?;
    assert!(
        (expiry + 10..=expiry + 70).contains(&boundary),
        "{boundary}"
    );
    wait_for_db_time(expiry + 10).await?;
    if database_now(&db.pool).await? + 5 < boundary {
        assert!(is_conflict(
            db.seed("signing-key", retirement.clone()).await
        ));
    }
    wait_for_db_time(boundary).await?;
    // Simulate interruption after public revocation and before seed destruction.
    registry.revoke("current").await?;
    let retired = db.twice("signing-key", retirement).await?;
    assert_eq!(retired["state"], "retired");
    assert_eq!(open_ring()?.state("current"), Some(keys::KeyState::Retired));

    // A revoked id that is already reserved in the registry cannot strand
    // a generated Next key in custody.
    let foreign = {
        let mut foreign_ring = keys::Keyring::create(
            key_settings.clone(),
            EncryptedFileStorage::from_key_file(
                directory.join("foreign-custody.bin"),
                &directory.join(WRAPPING_KEY_FILE),
            )?,
        )?;
        foreign_ring.generate_next("reserved")?
    };
    registry.publish(&foreign).await?;
    registry.revoke("reserved").await?;
    assert!(is_conflict(
        db.seed("signing-key", input("stage", "reserved")).await
    ));
    assert_eq!(open_ring()?.state("reserved"), None);

    // Emergency revocation can finish an interrupted stage without
    // publishing its public key as trusted even briefly.
    let unpublished = open_ring()?.generate_next("unpublished")?;
    db.twice("signing-key", input("revoke", "unpublished"))
        .await?;
    assert!(registry.publish(&unpublished).await.is_err());
    assert_eq!(
        open_ring()?.state("unpublished"),
        Some(keys::KeyState::Retired)
    );

    let signer = open_signer()?.expect("issuer opens active custody");
    signer.prepare().await?;
    let now = database_now(&db.pool).await?;
    let live_expiry = now + 30;
    let live = signer
        .sign_async(payload(live_expiry).as_bytes(), live_expiry, now)
        .await?;
    let (live_input, _) = live.rsplit_once('.').unwrap();
    drop(signer);

    let revoked = db.twice("signing-key", input("revoke", "next")).await?;
    assert_eq!(revoked["state"], "retired");
    let snapshot = registry.snapshot().await?;
    assert!(
        snapshot
            .trusted_key(
                keys::ISSUER,
                keys::PROFILE,
                CUSTODY_PURPOSE,
                "next",
                database_now(&db.pool).await?
            )?
            .is_none()
    );
    assert!(registry.publish(&next).await.is_err());
    assert!(is_conflict(
        db.seed("signing-key", input("stage", "next")).await
    ));
    let signer = open_signer()?.expect("issuer opens terminal custody");
    signer.prepare().await?;
    let now = database_now(&db.pool).await?;
    assert!(now < live_expiry);
    assert!(
        signer
            .resign_async(live_input, live_expiry, now)
            .await
            .is_err()
    );
    assert!(
        signer
            .sign_async(br#"{"purpose":"fresh_entry"}"#, now + 12, now)
            .await
            .is_err()
    );
    drop(signer);
    assert_eq!(
        db.twice("signing-key", input("stage", "replacement"))
            .await?["state"],
        "next"
    );
    db.close().await
}
