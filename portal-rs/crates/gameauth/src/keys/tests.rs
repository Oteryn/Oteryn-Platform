use super::*;
use sqlx::{PgPool, Row, postgres::PgPoolOptions};
use std::{cell::RefCell, collections::BTreeMap, fs, path::PathBuf};
use uuid::Uuid;
type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Default)]
struct Memory(RefCell<Option<Zeroizing<Vec<u8>>>>);
impl fmt::Debug for Memory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Memory([redacted])")
    }
}
impl KeyStorage for Memory {
    fn load(&self) -> Result<Option<Zeroizing<Vec<u8>>>, KeyError> {
        Ok(self.0.borrow().clone())
    }
    fn save(&self, plaintext: &[u8]) -> Result<(), KeyError> {
        *self.0.borrow_mut() = Some(Zeroizing::new(plaintext.to_vec()));
        Ok(())
    }
}
#[derive(Debug, Default)]
struct Trust(BTreeMap<String, TrustedKey>);
impl Trust {
    fn publish(&mut self, key: &PublicKey, now: u64) -> Result<(), KeyError> {
        self.0.insert(
            key.key_id.clone(),
            TrustedKey {
                public_key: trust::decode_key(&key.public_key)?,
                trusted_since: now,
            },
        );
        Ok(())
    }
}
impl SigningTrust for Trust {
    fn trusted_key(
        &self,
        issuer: &str,
        profile: &str,
        purpose: &str,
        kid: &str,
        _: u64,
    ) -> Result<Option<TrustedKey>, KeyError> {
        assert_eq!((issuer, profile, purpose), (ISSUER, PROFILE, "fresh_entry"));
        Ok(self.0.get(kid).copied())
    }
}
fn settings() -> Settings {
    Settings {
        enabled: true,
        key_purpose: "fresh_entry".into(),
        clock_uncertainty_seconds: 2,
    }
}
fn ring() -> Result<Keyring<Memory>, KeyError> {
    Keyring::create(settings(), Memory::default())
}

#[test]
fn rotation_overlap_resigns_old_and_signs_new_then_destroys_retired_seed() -> TestResult {
    let mut ring = ring()?;
    let mut trust = Trust::default();
    let old = ring.generate_next("old")?;
    assert_eq!(ring.activate("old", 100, &trust), Err(KeyError::Untrusted));
    trust.publish(&old, 100)?;
    assert_eq!(ring.activate("old", 106, &trust), Err(KeyError::TooEarly));
    ring.activate("old", 107, &trust)?;
    let original = ring.sign(b"header.payload", 137, 107, &trust)?;
    verify(
        trust.0["old"].public_key,
        b"header.payload",
        original.signature(),
    )?;
    let new = ring.generate_next("new")?;
    trust.publish(&new, 108)?;
    assert_eq!(ring.generate_next("third"), Err(KeyError::InvalidState));
    assert_eq!(ring.activate("new", 114, &trust), Err(KeyError::TooEarly));
    ring.activate("new", 115, &trust)?;
    let current = ring.sign(b"new.payload", 145, 115, &trust)?;
    assert_eq!(current.key_id(), "new");
    verify(
        trust.0["new"].public_key,
        b"new.payload",
        current.signature(),
    )?;
    assert_eq!(
        ring.resign(
            original.key_id(),
            original.signing_input(),
            original.expires_at(),
            116,
            &trust
        )?,
        original.signature()
    );
    assert_eq!(ring.publication_keys()?.len(), 2);
    assert_eq!(
        ring.retire("old", 143, &trust, false),
        Err(KeyError::TooEarly)
    );
    assert_eq!(
        ring.retire("old", 144, &trust, false),
        Err(KeyError::Untrusted)
    );
    trust.0.remove("old");
    ring.retire("old", 144, &trust, false)?;
    assert_eq!(ring.state("old"), Some(KeyState::Retired));
    assert!(ring.record("old")?.seed.is_none());
    assert_eq!(ring.publication_keys()?.len(), 1);
    assert!(
        ring.resign(
            original.key_id(),
            original.signing_input(),
            original.expires_at(),
            120,
            &trust
        )
        .is_err()
    );
    assert_eq!(ring.generate_next("old"), Err(KeyError::InvalidState));
    let storage = ring.storage;
    let mut reopened = Keyring::open(settings(), storage)?;
    assert_eq!(reopened.state("old"), Some(KeyState::Retired));
    reopened.generate_next("third")?;
    Ok(())
}
/// Unknown fields are refused, so a new field would lock an older build out.
#[test]
fn custody_format_stays_readable_by_older_builds() -> TestResult {
    let mut ring = ring()?;
    let mut trust = Trust::default();
    trust.publish(&ring.generate_next("key")?, 100)?;
    ring.activate("key", 107, &trust)?;
    ring.sign(b"header.payload", 137, 107, &trust)?;
    let bytes = ring.storage.load()?.ok_or("custody missing")?;
    let stored: serde_json::Value = serde_json::from_slice(&bytes)?;
    let fields = |value: &serde_json::Value| -> Option<Vec<String>> {
        let mut names: Vec<_> = value.as_object()?.keys().cloned().collect();
        names.sort();
        Some(names)
    };
    assert_eq!(
        fields(&stored).ok_or("root object")?,
        ["purpose", "records", "version"]
    );
    let record = &stored["records"][0];
    assert_eq!(
        fields(record).ok_or("record object")?,
        ["kid", "last_expiry", "public_key", "seed", "state"]
    );
    assert_eq!(stored["version"], 1);
    assert_eq!(record["last_expiry"], 137);
    Ok(())
}
#[test]
fn disabled_bad_input_and_unknown_state_deny() -> TestResult {
    assert!(matches!(
        Keyring::open(Settings::default(), Memory::default()),
        Err(KeyError::Disabled)
    ));
    let mut ring = ring()?;
    for kid in ["", "bad\n", "bad key", "\"injected"] {
        assert_eq!(ring.generate_next(kid), Err(KeyError::BadInput));
    }
    assert_eq!(ring.generate_next(&"a".repeat(65)), Err(KeyError::BadInput));
    let mut trust = Trust::default();
    trust.publish(&ring.generate_next("key")?, 100)?;
    ring.activate("key", 107, &trust)?;
    for (input, expiry) in [
        (b"".as_slice(), 120),
        (b"x", 106),
        (b"x", 111),
        (b"x", 138),
        (&[255], 120),
    ] {
        assert!(matches!(
            ring.sign(input, expiry, 107, &trust),
            Err(KeyError::BadInput)
        ));
    }
    assert!(ring.sign(&vec![b'a'; 4010], 120, 107, &trust).is_err());
    assert_eq!(
        ring.activate("missing", 110, &trust),
        Err(KeyError::InvalidState)
    );
    assert_eq!(
        ring.retire("missing", 110, &trust, true),
        Err(KeyError::InvalidState)
    );
    assert!(verify([0; 32], b"x", &[0; 63]).is_err());
    Ok(())
}
#[test]
fn release_readiness_requires_a_current_matching_active_key() -> TestResult {
    let mut ring = ring()?;
    let mut trust = Trust::default();
    let key = ring.generate_next("candidate")?;
    trust.publish(&key, 100)?;
    assert_eq!(
        ring.check_signing_ready(107, &trust),
        Err(KeyError::InvalidState)
    );
    ring.activate("candidate", 107, &trust)?;
    ring.check_signing_ready(107, &trust)?;
    let published = trust
        .0
        .get_mut("candidate")
        .ok_or("missing published key")?;
    published.public_key = [0; 32];
    assert_eq!(
        ring.check_signing_ready(107, &trust),
        Err(KeyError::Untrusted)
    );
    trust.publish(&key, 108)?;
    assert_eq!(
        ring.check_signing_ready(107, &trust),
        Err(KeyError::Untrusted)
    );
    Ok(())
}

#[test]
fn revoked_wrong_key_bad_replay_and_future_trust_deny() -> TestResult {
    let mut ring = ring()?;
    let mut trust = Trust::default();
    let key = ring.generate_next("key")?;
    trust.publish(&key, 100)?;
    ring.activate("key", 107, &trust)?;
    let grant = ring.sign(b"header.payload", 130, 107, &trust)?;
    assert_eq!(
        ring.resign(grant.key_id(), &[255], grant.expires_at(), 108, &trust),
        Err(KeyError::BadInput)
    );
    assert!(
        ring.resign(
            grant.key_id(),
            grant.signing_input(),
            grant.expires_at(),
            130,
            &trust
        )
        .is_err()
    );
    trust.0.get_mut("key").ok_or("missing")?.public_key = [0; 32];
    assert!(matches!(
        ring.sign(b"x", 130, 110, &trust),
        Err(KeyError::Untrusted)
    ));
    trust.publish(&key, 200)?;
    assert!(matches!(
        ring.sign(b"x", 130, 110, &trust),
        Err(KeyError::Untrusted)
    ));
    trust.0.remove("key");
    assert!(matches!(
        ring.sign(b"x", 130, 110, &trust),
        Err(KeyError::Untrusted)
    ));
    ring.retire("key", 110, &trust, true)?;
    assert!(
        ring.resign(
            grant.key_id(),
            grant.signing_input(),
            grant.expires_at(),
            111,
            &trust
        )
        .is_err()
    );
    assert!(ring.sign(b"x", 130, 111, &trust).is_err());
    Ok(())
}
#[test]
fn corrupt_snapshot_denies_and_debug_redacts_seed() -> TestResult {
    let mut ring = ring()?;
    ring.generate_next("key")?;
    let seed = ring.record("key")?.seed.as_ref().ok_or("seed")?;
    assert!(!format!("{ring:?}").contains(&format!("{:?}", seed.0)));
    let mut corrupt = ring.live.state.clone();
    corrupt.records[0].state = KeyState::Retired;
    let storage = Memory::default();
    storage.save(&serde_json::to_vec(&corrupt)?)?;
    assert!(matches!(
        Keyring::open(settings(), storage),
        Err(KeyError::InvalidState)
    ));
    let storage = Memory::default();
    storage.save(br#"{"version":1,"purpose":"fresh_entry","records":[{"state":"unknown"}]}"#)?;
    assert!(Keyring::open(settings(), storage).is_err());
    Ok(())
}
#[test]
fn uncertain_write_poisoning_never_returns_signature() -> TestResult {
    #[derive(Debug, Default)]
    struct Failing {
        memory: Memory,
        writes: std::cell::Cell<u8>,
    }
    impl KeyStorage for Failing {
        fn load(&self) -> Result<Option<Zeroizing<Vec<u8>>>, KeyError> {
            self.memory.load()
        }
        fn save(&self, bytes: &[u8]) -> Result<(), KeyError> {
            self.writes.set(self.writes.get() + 1);
            self.memory.save(bytes)?;
            if self.writes.get() >= 4 {
                Err(KeyError::Unavailable(Cause::new(CauseKind::Io(
                    std::io::ErrorKind::StorageFull,
                ))))
            } else {
                Ok(())
            }
        }
    }
    let mut ring = Keyring::create(settings(), Failing::default())?;
    let mut trust = Trust::default();
    trust.publish(&ring.generate_next("key")?, 100)?;
    ring.activate("key", 107, &trust)?;
    // The uncertain write keeps the storage's own cause and site.
    assert!(matches!(
        ring.sign(b"header.payload", 120, 107, &trust),
        Err(KeyError::Unavailable(c)) if c.kind() == CauseKind::Io(std::io::ErrorKind::StorageFull)
            && c.site().file().ends_with("keys/tests.rs")
    ));
    for refused in [
        ring.publication_keys().map(|_| ()),
        ring.generate_next("next").map(|_| ()),
    ] {
        assert!(
            matches!(refused, Err(KeyError::Unavailable(c)) if c.kind() == CauseKind::Poisoned
                && c.site().file().ends_with("keys/mod.rs")),
            "{refused:?}"
        );
    }
    Ok(())
}
#[test]
fn game_consumer_signature_fixture() -> TestResult {
    // SOURCE: Oteryn/Oteryn-Game @857f15f376907c592bb28d854fccff18a15cdf87,
    // crates/gameplay/foundation/src/foundation/fnd04_verifier.rs,
    // signature_validation_only_uses_verifier_fixed_trust_keys. Test-only seed
    // and signing input; fixed signature independently checked with libsodium.
    let input = b"eyJhbGciOiJFZDI1NTE5Iiwia2lkIjoiZnJlc2giLCJ0eXAiOiJ4In0.e30";
    let public = hex("ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c")?;
    let signature = hex(
        "d098fe96ee1c09587a79abdf4dc7bdedf7be93446b76ebdc096c9790e2cf991dbb31f1695987980629e26e0b7ffa5768452f0a01d2d662af4de31a46c4e66507",
    )?;
    let record = Record {
        kid: "fresh".into(),
        public_key: public.as_slice().try_into()?,
        seed: Some(Seed([7; 32])),
        state: KeyState::Active,
        last_expiry: 0,
    };
    assert_eq!(sign(&record, input)?.as_slice(), signature);
    verify(record.public_key, input, &signature)?;
    assert!(verify(record.public_key, b"changed.payload", &signature).is_err());
    Ok(())
}
fn hex(value: &str) -> Result<Vec<u8>, std::num::ParseIntError> {
    (0..value.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&value[i..i + 2], 16))
        .collect()
}
struct Directory(PathBuf);
impl Directory {
    fn new() -> Result<Self, std::io::Error> {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!("portal-keys-{}", Uuid::now_v7()));
        fs::create_dir(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(Self(path))
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
#[test]
fn encrypted_storage_roundtrip_tampering_and_permissions() -> TestResult {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = Directory::new()?;
    let wrapping = dir.0.join("wrapping");
    fs::write(&wrapping, [19; 32])?;
    fs::set_permissions(&wrapping, fs::Permissions::from_mode(0o600))?;
    let path = dir.0.join("custody");
    let storage = EncryptedFileStorage::from_key_file(&path, &wrapping)?;
    assert!(storage.load()?.is_none());
    assert!(EncryptedFileStorage::from_key_file(&path, &wrapping).is_err());
    storage.save(b"private test material")?;
    let first = fs::read(&path)?;
    assert!(!first.windows(7).any(|w| w == b"private"));
    assert_eq!(
        storage.load()?.ok_or("load")?.as_slice(),
        b"private test material"
    );
    storage.save(b"private test material")?;
    assert_ne!(fs::read(&path)?, first);
    let mut corrupt = fs::read(&path)?;
    corrupt[15] ^= 1;
    fs::write(&path, corrupt)?;
    assert!(matches!(storage.load(), Err(KeyError::InvalidState)));
    fs::set_permissions(&wrapping, fs::Permissions::from_mode(0o644))?;
    assert!(EncryptedFileStorage::from_key_file(&path, &wrapping).is_err());
    fs::set_permissions(&wrapping, fs::Permissions::from_mode(0o600))?;
    let link = dir.0.join("link");
    symlink(&wrapping, &link)?;
    assert!(EncryptedFileStorage::from_key_file(&path, &link).is_err());
    fs::remove_file(&path)?;
    symlink(&wrapping, &path)?;
    assert!(storage.save(b"x").is_err());
    assert!(storage.load().is_err());
    Ok(())
}

#[test]
fn production_custody_reopens_with_overlap_and_expiry_history() -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    let dir = Directory::new()?;
    let wrapping = dir.0.join("wrapping");
    fs::write(&wrapping, [21; 32])?;
    fs::set_permissions(&wrapping, fs::Permissions::from_mode(0o600))?;
    let path = dir.0.join("custody");
    let storage = EncryptedFileStorage::from_key_file(&path, &wrapping)?;
    assert!(Keyring::open(settings(), storage).is_err());
    let storage = EncryptedFileStorage::from_key_file(&path, &wrapping)?;
    let mut ring = Keyring::create(settings(), storage)?;
    let mut trust = Trust::default();
    trust.publish(&ring.generate_next("key")?, 100)?;
    ring.activate("key", 107, &trust)?;
    let original = ring.sign(b"header.payload", 130, 107, &trust)?;
    trust.publish(&ring.generate_next("next")?, 108)?;
    ring.activate("next", 115, &trust)?;
    assert_eq!(ring.retire_after("key")?, 137);
    drop(ring);
    let storage = EncryptedFileStorage::from_key_file(&path, &wrapping)?;
    let ring = Keyring::open(settings(), storage)?;
    assert_eq!(ring.state("key"), Some(KeyState::Retiring));
    assert_eq!(ring.state("next"), Some(KeyState::Active));
    assert_eq!(
        ring.resign(
            original.key_id(),
            original.signing_input(),
            original.expires_at(),
            116,
            &trust
        )?,
        original.signature()
    );
    assert_eq!(ring.retire_after("key")?, 137);
    Ok(())
}

struct Database {
    pool: PgPool,
    admin: PgPool,
    schema: String,
    directory: Directory,
}
impl Database {
    async fn new() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIP signing-key PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await?;
        let schema = format!("keys_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let search_path = schema.clone();
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .after_connect(move |conn, _| {
                let path = search_path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(path)
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        sqlx::raw_sql(include_str!(
            "../../../../migrations/20261105220101_t19c_signing_trust.sql"
        ))
        .execute(&pool)
        .await?;
        sqlx::raw_sql(include_str!(
            "../../../../migrations/20261105151801_t19b_native_observations.sql"
        ))
        .execute(&pool)
        .await?;
        Ok(Some(Self {
            pool,
            admin,
            schema,
            directory: Directory::new()?,
        }))
    }
    fn registry(&self) -> Result<PublicTrustRegistry, KeyError> {
        PublicTrustRegistry::new(self.pool.clone(), settings(), self.directory.0.clone())
    }
    async fn close(self) -> TestResult {
        self.pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.admin)
        .await?;
        self.admin.close().await;
        Ok(())
    }
    async fn now(&self) -> Result<u64, sqlx::Error> {
        let now: i64 =
            sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
                .fetch_one(&self.pool)
                .await?;
        Ok(now as u64)
    }
}
#[tokio::test]
async fn postgres_fresh_release_readiness_requires_writable_custody() -> TestResult {
    release_readiness_requires_writable_custody(Scope::Fresh).await
}

#[tokio::test]
async fn postgres_recovery_release_readiness_requires_writable_custody() -> TestResult {
    release_readiness_requires_writable_custody(Scope::Recovery).await
}

async fn release_readiness_requires_writable_custody(scope: Scope) -> TestResult {
    use crate::admission::{Error, GrantSigner, KeyringSigner};
    use std::os::unix::fs::PermissionsExt;

    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let custody_dir = Directory::new()?;
    let path = custody_dir.0.join("custody");
    let wrapping = custody_dir.0.join("wrapping");
    EncryptedFileStorage::create_key_file(&wrapping)?;
    let storage = || EncryptedFileStorage::from_key_file(&path, &wrapping);
    let settings = match scope {
        Scope::Fresh => settings(),
        Scope::Recovery => Settings {
            key_purpose: RECOVERY_KEY_PURPOSE.into(),
            ..settings()
        },
    };
    let registry = PublicTrustRegistry::new_scoped(
        db.pool.clone(),
        settings.clone(),
        scope,
        db.directory.0.clone(),
    )?;
    let mut ring = Keyring::create_scoped(settings.clone(), scope, storage()?)?;
    let key = ring.generate_next("active")?;
    registry.publish(&key).await?;
    sqlx::query("UPDATE native_game_signing_trust_key_versions SET trusted_at=clock_timestamp()-interval '10 seconds'")
        .execute(&db.pool).await?;
    let trust = registry.snapshot().await?;
    ring.activate(&key.key_id, trust.observed_at(), &trust)?;
    drop(ring);

    let open_signer = || -> Result<KeyringSigner<EncryptedFileStorage>, KeyError> {
        let ring = Keyring::open_scoped(settings.clone(), scope, storage()?)?;
        Ok(match scope {
            Scope::Fresh => KeyringSigner::new(ring, registry.clone()),
            Scope::Recovery => KeyringSigner::recovery(ring, registry.clone()),
        })
    };
    let signer = open_signer()?;
    let readiness: &dyn GrantSigner = &signer;
    readiness.release_ready().await?;
    signer.prepare().await?;
    let now = db.now().await?;
    let previous = signer
        .sign_async(
            format!(r#"{{"exp":{}}}"#, now + 15).as_bytes(),
            now + 15,
            now,
        )
        .await?;
    let (previous_input, _) = previous.rsplit_once('.').ok_or("missing signature")?;
    let persisted = fs::read(&path)?;

    fs::set_permissions(&custody_dir.0, fs::Permissions::from_mode(0o500))?;
    let unavailable = readiness.release_ready().await;
    fs::set_permissions(&custody_dir.0, fs::Permissions::from_mode(0o700))?;
    assert!(matches!(unavailable, Err(Error::Unavailable)));
    assert_eq!(fs::read(&path)?, persisted);

    // Readiness retries on the running signer.
    readiness.release_ready().await?;
    drop(signer);

    // A reopened signer must write before its first grant. That grant must retain
    // its newer expiry, with the 60 seconds reserved ahead, across either ordering
    // of the two custody writes.
    let signer = open_signer()?;
    let readiness: &dyn GrantSigner = &signer;
    signer.prepare().await?;
    let issued = db.now().await?;
    let payload = format!(r#"{{"new":true,"exp":{}}}"#, issued + 30);
    let (ready, token) = tokio::join!(
        readiness.release_ready(),
        signer.sign_async(payload.as_bytes(), issued + 30, issued),
    );
    ready?;
    let token = token?;
    let (input, _) = token.rsplit_once('.').ok_or("missing signature")?;
    drop(signer);
    let ring = Keyring::open_scoped(settings.clone(), scope, storage()?)?;
    assert!(
        ring.record(&key.key_id)?.last_expiry >= issued + 90,
        "the reservation is durable"
    );
    drop(ring);

    let restarted = open_signer()?;
    restarted.release_ready().await?;
    restarted.prepare().await?;
    let replayed_at = db.now().await?;
    assert_eq!(
        restarted
            .resign_async(previous_input, now + 15, replayed_at)
            .await?,
        previous
    );
    assert_eq!(
        restarted
            .resign_async(input, issued + 30, replayed_at)
            .await?,
        token
    );
    // The reserved custody bound is higher, but this grant ends at `issued + 30`.
    assert!(matches!(
        restarted
            .resign_async(input, issued + 31, replayed_at)
            .await,
        Err(Error::ReconciliationRequired)
    ));
    registry.revoke(&key.key_id).await?;
    assert!(matches!(
        restarted.release_ready().await,
        Err(Error::Unavailable)
    ));
    db.close().await
}

#[tokio::test]
async fn postgres_publication_rotation_evidence_and_terminal_revocation() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let registry = db.registry()?;
    let mut ring = ring()?;
    let old = ring.generate_next("old")?;
    registry.publish(&old).await?;
    registry.publish(&old).await?;
    sqlx::query("UPDATE native_game_signing_trust_key_versions SET trusted_at=clock_timestamp()-interval '10 seconds'").execute(&db.pool).await?;
    let snapshot = registry.snapshot().await?;
    let now = snapshot.observed_at();
    ring.activate("old", now, &snapshot)?;
    let signed = ring.sign(b"old.payload", now + 20, now, &snapshot)?;
    let new = ring.generate_next("new")?;
    registry.publish(&new).await?;
    // Force the second boundary that a busy CI runner can cross between
    // capturing `now` and reading the post-publication snapshot.
    sqlx::query("SELECT pg_sleep(greatest(0, $1::double precision + 1.05 - extract(epoch FROM clock_timestamp())))")
        .bind(now as f64).execute(&db.pool).await?;
    let snapshot = registry.snapshot().await?;
    assert!(matches!(
        ring.activate("new", now, &snapshot),
        Err(KeyError::Unavailable(c)) if c.kind() == CauseKind::Stale
    ));
    let now = snapshot.observed_at();
    assert!(matches!(
        ring.activate("new", now, &snapshot),
        Err(KeyError::TooEarly | KeyError::Untrusted)
    ));
    sqlx::query("UPDATE native_game_signing_trust_key_versions SET trusted_at=clock_timestamp()-interval '10 seconds'").execute(&db.pool).await?;
    let snapshot = registry.snapshot().await?;
    let now = snapshot.observed_at();
    ring.activate("new", now, &snapshot)?;
    assert_eq!(
        ring.resign(
            signed.key_id(),
            signed.signing_input(),
            signed.expires_at(),
            now,
            &snapshot
        )?,
        signed.signature()
    );
    let fresh = ring.sign(b"new.payload", now + 20, now, &snapshot)?;
    verify(
        trust::decode_key(&new.public_key)?,
        b"new.payload",
        fresh.signature(),
    )?;
    // Read through the real evidence producer, not a parallel public key route.
    use oteryn_internal_api::canonical::{self, Value};
    let value = canonical::decode(format!(r#"{{"version":1,"operation":"ReadFreshSigningTrustV1","issuer":"{ISSUER}","profile":"{PROFILE}","key_purpose":"fresh_entry","key_id":"old"}}"#).as_bytes(), 2048, 4)?;
    let request = crate::evidence::EvidenceRequest::decode(&value).map_err(|_| "request decode")?;
    let config = crate::evidence::Settings {
        enabled: true,
        activated: true,
        witness_directory: db.directory.0.clone(),
        source_authority: "platform".into(),
        fresh_account_purpose: "security".into(),
        fresh_account_scope: "admission".into(),
        fresh_key_purpose: "fresh_entry".into(),
        ..Default::default()
    };
    let response = crate::evidence::observe(&db.pool, &config, &request).await;
    let rendered = String::from_utf8(canonical::encode(&response)?)?;
    assert!(rendered.contains(&old.public_key), "{rendered}");
    assert!(rendered.contains("\"trusted\":true"));
    registry.revoke("old").await?;
    registry.revoke("old").await?;
    let snapshot = registry.snapshot().await?;
    assert!(
        ring.resign(
            signed.key_id(),
            signed.signing_input(),
            signed.expires_at(),
            db.now().await?,
            &snapshot
        )
        .is_err()
    );
    ring.retire("old", db.now().await?, &snapshot, true)?;
    assert!(registry.publish(&old).await.is_err());
    let response = crate::evidence::observe(&db.pool, &config, &request).await;
    assert!(String::from_utf8(canonical::encode(&response)?)?.contains("\"trusted\":false"));
    assert!(matches!(response, Value::Object(_)));
    db.close().await?;
    eprintln!(
        "postgres_publication_rotation_evidence_and_terminal_revocation duration: {:?}",
        started.elapsed()
    );
    Ok(())
}
#[tokio::test]
async fn postgres_refuses_third_rebinding_bad_input_and_stale_snapshot() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let registry = db.registry()?;
    let mut ring = ring()?;
    let a = ring.generate_next("a")?;
    registry.publish(&a).await?;
    let b = PublicKey {
        key_id: "b".into(),
        public_key: URL_SAFE_NO_PAD
            .encode(SigningKey::from_bytes(&[12; 32]).verifying_key().to_bytes()),
    };
    registry.publish(&b).await?;
    let c = PublicKey {
        key_id: "c".into(),
        public_key: URL_SAFE_NO_PAD
            .encode(SigningKey::from_bytes(&[13; 32]).verifying_key().to_bytes()),
    };
    assert_eq!(registry.publish(&c).await, Err(KeyError::InvalidState));
    let rebound = PublicKey {
        key_id: "a".into(),
        public_key: b.public_key.clone(),
    };
    assert!(registry.publish(&rebound).await.is_err());
    assert_eq!(
        registry
            .publish(&PublicKey {
                key_id: "bad\n".into(),
                public_key: a.public_key.clone()
            })
            .await,
        Err(KeyError::BadInput)
    );
    assert_eq!(
        registry
            .publish(&PublicKey {
                key_id: "bad".into(),
                public_key: "bad".into()
            })
            .await,
        Err(KeyError::BadInput)
    );
    let snapshot = registry.snapshot().await?;
    assert!(matches!(
        snapshot.trusted_key(ISSUER, PROFILE, "fresh_entry", "a", db.now().await? + 6),
        Err(KeyError::Unavailable(c)) if c.kind() == CauseKind::Stale
    ));
    // A fresh snapshot asked for another scope is a mismatch, not stale.
    let now = snapshot.observed_at();
    assert!(matches!(
        snapshot.trusted_key(RECOVERY_ISSUER, PROFILE, "fresh_entry", "a", now),
        Err(KeyError::Unavailable(c)) if c.kind() == CauseKind::Mismatch
            && c.site().file().ends_with("keys/trust.rs")
    ));
    assert!(matches!(
        snapshot.trusted_key(ISSUER, PROFILE, "other_purpose", "a", now),
        Err(KeyError::Unavailable(c)) if c.kind() == CauseKind::Mismatch
    ));
    assert!(
        snapshot
            .trusted_key(ISSUER, PROFILE, "fresh_entry", "a", now)
            .is_ok()
    );
    registry.revoke("a").await?;
    assert!(registry.publish(&a).await.is_err());
    registry.publish(&c).await?;
    db.close().await
}
#[tokio::test]
async fn postgres_witness_ahead_restore_and_missing_state_deny() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let registry = db.registry()?;
    let mut ring = ring()?;
    let key = ring.generate_next("key")?;
    registry.publish(&key).await?;
    let ns = crate::evidence::trust_state_namespace(ISSUER, PROFILE, "fresh_entry")
        .map_err(|_| "namespace")?;
    let revision: i64 =
        sqlx::query("SELECT issuer_revision FROM native_game_signing_trust_profiles")
            .fetch_one(&db.pool)
            .await?
            .try_get("issuer_revision")?;
    let witness =
        crate::evidence::Witness::lock(&db.directory.0, &ns).map_err(|_| "witness lock")?;
    witness
        .advance(&ns, revision + 1)
        .map_err(|_| "witness advance")?;
    drop(witness);
    assert!(registry.snapshot().await.is_err());
    assert!(registry.publish(&key).await.is_err());
    assert!(registry.revoke("key").await.is_err());
    sqlx::query("DELETE FROM native_game_signing_trust_key_versions")
        .execute(&db.pool)
        .await?;
    sqlx::query("DELETE FROM native_game_signing_trust_profiles")
        .execute(&db.pool)
        .await?;
    assert!(registry.publish(&key).await.is_err());
    db.close().await
}

/// Records the trust scope a ring asks for.
#[derive(Debug, Default)]
struct ScopedTrust(
    std::sync::Mutex<Vec<(String, String, String)>>,
    BTreeMap<String, TrustedKey>,
);
impl SigningTrust for ScopedTrust {
    fn trusted_key(
        &self,
        issuer: &str,
        profile: &str,
        purpose: &str,
        kid: &str,
        _: u64,
    ) -> Result<Option<TrustedKey>, KeyError> {
        self.0.lock().map_err(|_| KeyError::InvalidState)?.push((
            issuer.into(),
            profile.into(),
            purpose.into(),
        ));
        Ok(self.1.get(kid).copied())
    }
}
fn recovery_settings() -> Settings {
    Settings {
        key_purpose: RECOVERY_KEY_PURPOSE.into(),
        ..settings()
    }
}

#[test]
fn recovery_scope_is_a_separate_purpose_and_trust_scope() -> TestResult {
    // Each scope refuses the other's purpose, in both directions (§19.5).
    assert_eq!(
        Keyring::create_scoped(settings(), Scope::Recovery, Memory::default()).err(),
        Some(KeyError::BadInput)
    );
    assert_eq!(
        Keyring::create(recovery_settings(), Memory::default()).err(),
        Some(KeyError::BadInput)
    );
    let mut ring = Keyring::create_scoped(recovery_settings(), Scope::Recovery, Memory::default())?;
    let key = ring.generate_next("recovery-1")?;
    let mut trust = ScopedTrust::default();
    trust.1.insert(
        key.key_id.clone(),
        TrustedKey {
            public_key: trust::decode_key(&key.public_key)?,
            trusted_since: 100,
        },
    );
    ring.activate("recovery-1", 107, &trust)?;
    let signed = ring.sign(b"header.payload", 137, 107, &trust)?;
    verify(
        trust.1["recovery-1"].public_key,
        b"header.payload",
        signed.signature(),
    )?;
    let asked = trust.0.lock().map_err(|_| "poisoned")?.clone();
    assert!(!asked.is_empty());
    for (issuer, profile, purpose) in asked {
        assert_eq!(
            (issuer.as_str(), profile.as_str(), purpose.as_str()),
            (RECOVERY_ISSUER, RECOVERY_PROFILE, RECOVERY_KEY_PURPOSE)
        );
    }
    Ok(())
}

#[test]
fn recovery_custody_never_opens_in_the_fresh_scope() -> TestResult {
    let ring = Keyring::create_scoped(recovery_settings(), Scope::Recovery, Memory::default())?;
    let saved = || Memory(RefCell::new(ring.storage.0.borrow().clone()));
    assert_eq!(
        Keyring::open(recovery_settings(), saved()).err(),
        Some(KeyError::BadInput)
    );
    assert_eq!(
        Keyring::open(settings(), saved()).err(),
        Some(KeyError::InvalidState)
    );
    Keyring::open_scoped(recovery_settings(), Scope::Recovery, saved())?;
    Ok(())
}

#[tokio::test]
async fn audit05_07_revoked_history_is_not_materialized() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let registry = db.registry()?;
    let mut ring = ring()?;
    registry.publish(&ring.generate_next("live-a")?).await?;
    registry
        .publish(&PublicKey {
            key_id: "live-b".into(),
            public_key: URL_SAFE_NO_PAD
                .encode(SigningKey::from_bytes(&[19; 32]).verifying_key().to_bytes()),
        })
        .await?;
    let id: Uuid = sqlx::query_scalar("SELECT id FROM native_game_signing_trust_profiles LIMIT 1")
        .fetch_one(&db.pool)
        .await?;
    sqlx::query("INSERT INTO native_game_signing_trust_key_versions(profile_id,key_id,key_revision,public_key,trusted,trusted_at,revoked_at) SELECT $1,'retired-'||n,1,$2,false,clock_timestamp(),clock_timestamp() FROM generate_series(1,10000) n")
        .bind(id).bind(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([42_u8;32])).execute(&db.pool).await?;
    let mut tx = db.pool.begin().await?;
    let rows = trust::latest_trusted(&mut tx, id).await?;
    assert_eq!(rows.len(), 2, "revoked history was materialized");
    tx.rollback().await?;
    registry.snapshot().await?;
    db.close().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit05_08_cross_scope_publication_is_serialized() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let fresh = db.registry()?;
    let recovery = PublicTrustRegistry::new_scoped(
        db.pool.clone(),
        Settings {
            key_purpose: RECOVERY_KEY_PURPOSE.into(),
            ..settings()
        },
        Scope::Recovery,
        db.directory.0.clone(),
    )?;
    let mut ring = ring()?;
    let key = ring.generate_next("shared-scope-key")?;
    let mut barrier = db.pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(715110005)")
        .execute(&mut *barrier)
        .await?;
    let other = key.clone();
    let a = tokio::spawn(async move { fresh.publish(&key).await });
    let b = tokio::spawn(async move { recovery.publish(&other).await });
    // Both publishers must wait at the common gate before checking cross-scope ownership.
    let waits = tokio::time::timeout(std::time::Duration::from_secs(2),async {
        loop {
            let count: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_locks WHERE database=(SELECT oid FROM pg_database WHERE datname=current_database()) AND pg_backend_pid()=ANY(pg_blocking_pids(pid)) AND locktype='advisory' AND objid=715110005 AND NOT granted").fetch_one(&mut *barrier).await?;
            if count >= 2 { break; }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Ok::<_,sqlx::Error>(())
    }).await;
    // Check that both publications remain blocked while the ownership gate is held.
    sqlx::query("SELECT pg_sleep(0.1)")
        .execute(&mut *barrier)
        .await?;
    assert!(!a.is_finished() && !b.is_finished());
    barrier.commit().await?;
    let (a, b) = (a.await?, b.await?);
    assert!(
        waits.is_ok(),
        "publishers bypassed the shared ownership gate"
    );
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    let (issuer,public): (String,String) = sqlx::query_as("SELECT p.issuer,k.public_key FROM native_game_signing_trust_profiles p JOIN native_game_signing_trust_key_versions k ON p.id=k.profile_id LIMIT 1").fetch_one(&db.pool).await?;
    let scope = if issuer == ISSUER {
        Scope::Recovery
    } else {
        Scope::Fresh
    };
    let purpose = if scope == Scope::Recovery {
        RECOVERY_KEY_PURPOSE
    } else {
        "fresh_entry"
    };
    let opposite = PublicTrustRegistry::new_scoped(
        db.pool.clone(),
        Settings {
            key_purpose: purpose.into(),
            ..settings()
        },
        scope,
        db.directory.0.clone(),
    )?;
    assert_eq!(
        opposite
            .publish(&PublicKey {
                key_id: "another-kid".into(),
                public_key: public
            })
            .await,
        Err(KeyError::InvalidState)
    );
    db.close().await
}

/// The `Unavailable` cause of `result`, or a test failure naming what came back.
fn cause_of<T: fmt::Debug>(result: Result<T, KeyError>) -> Result<Cause, String> {
    match result {
        Err(KeyError::Unavailable(cause)) => Ok(cause),
        other => Err(format!("expected Unavailable, got {other:?}")),
    }
}
/// A pool whose only connection the caller holds; acquiring waits 200 ms.
async fn one_connection_pool() -> Result<PgPool, Box<dyn std::error::Error>> {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    Ok(PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_millis(200))
        .connect(&url)
        .await?)
}
#[tokio::test]
async fn unavailable_cause_pool_busy_is_pool_timeout_in_trust() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let busy = one_connection_pool().await?;
    let held = busy.acquire().await?;
    let registry = PublicTrustRegistry::new(busy.clone(), settings(), db.directory.0.clone())?;
    let key = ring()?.generate_next("pool-busy")?;
    let published = registry.publish(&key).await;
    let snapshot = registry.snapshot().await;
    drop(held);
    busy.close().await;
    for cause in [cause_of(published)?, cause_of(snapshot.map(|_| ()))?] {
        assert_eq!(cause.kind(), CauseKind::PoolTimeout, "{cause:?}");
        assert!(cause.site().file().ends_with("keys/trust.rs"), "{cause:?}");
        eprintln!("pool busy cause: {cause:?}");
    }
    eprintln!(
        "unavailable_cause_pool_busy_is_pool_timeout_in_trust duration: {:?}",
        started.elapsed()
    );
    db.close().await
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unavailable_cause_advisory_key_held_is_statement_timeout() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let key = ring()?.generate_next("advisory-held")?;
    let mut barrier = db.pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(715110005)")
        .execute(&mut *barrier)
        .await?;
    // An idle connection is ready, so a slow connect cannot spend the deadline.
    sqlx::query("SELECT 1").execute(&db.pool).await?;
    let registry = db
        .registry()?
        .with_deadline(tokio::time::Instant::now() + std::time::Duration::from_secs(3));
    let published = registry.publish(&key).await;
    barrier.rollback().await?;
    let cause = cause_of(published)?;
    // bound_waits sets statement_timeout and lock_timeout to the same value.
    // The statement timer starts before the lock wait does, so it always
    // fires first: 57014 (query_canceled), never 55P03 (lock_not_available).
    assert_eq!(cause.kind(), CauseKind::Sqlstate(*b"57014"), "{cause:?}");
    assert_eq!(format!("{:?}", cause.kind()), r#"Sqlstate("57014")"#);
    assert!(cause.site().file().ends_with("keys/trust.rs"), "{cause:?}");
    eprintln!("advisory key held cause: {cause:?}");
    eprintln!(
        "unavailable_cause_advisory_key_held_is_statement_timeout duration: {:?}",
        started.elapsed()
    );
    db.close().await
}
#[tokio::test]
async fn unavailable_cause_witness_held_is_lock_busy() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let registry = db.registry()?;
    let key = ring()?.generate_next("witness-held")?;
    let namespace = crate::evidence::trust_state_namespace(ISSUER, PROFILE, "fresh_entry")
        .map_err(|_| "namespace")?;
    let held =
        crate::evidence::Witness::lock(&db.directory.0, &namespace).map_err(|_| "witness lock")?;
    let published = registry.publish(&key).await;
    drop(held);
    let cause = cause_of(published)?;
    assert_eq!(cause.kind(), CauseKind::LockBusy, "{cause:?}");
    assert!(cause.site().file().ends_with("keys/trust.rs"), "{cause:?}");
    eprintln!("witness held cause: {cause:?}");
    // The lock is free again: the same publication now succeeds.
    registry.publish(&key).await?;
    eprintln!(
        "unavailable_cause_witness_held_is_lock_busy duration: {:?}",
        started.elapsed()
    );
    db.close().await
}
#[tokio::test]
async fn unavailable_cause_never_reaches_the_503_body() -> TestResult {
    use crate::admission::{Error, GrantSigner, KeyringSigner, RecoveryError};
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let busy = one_connection_pool().await?;
    let held = busy.acquire().await?;
    let registry = PublicTrustRegistry::new(busy.clone(), settings(), db.directory.0.clone())?;
    let cause = cause_of(registry.snapshot().await.map(|_| ()))?;
    assert_eq!(cause.kind(), CauseKind::PoolTimeout, "{cause:?}");
    let detail = KeyError::Unavailable(cause).to_string();
    assert!(detail.contains("keys/trust.rs:") && detail.contains("PoolTimeout"));
    // The same refusal inside the grant signer's trust refresh.
    let signer = KeyringSigner::new(ring()?, registry);
    let error = signer.prepare().await.err();
    drop(held);
    busy.close().await;
    assert_eq!(error, Some(Error::Unavailable));
    let error = Error::Unavailable;
    let attempt = "0192b3c4-5d6e-7f80-9a1b-2c3d4e5f6a7b";
    assert_eq!(error.status().as_u16(), 503);
    let recovery = RecoveryError::from(error);
    assert_eq!(recovery.status().as_u16(), 503);
    let fixture = include_bytes!(
        "../../../../../docs/contracts/fixtures/native-gateway-protocol3-v1/recover-unavailable.json"
    );
    let fixture = fixture.strip_suffix(b"\n").unwrap_or(fixture);
    let bodies = [
        (
            error.body(Some(attempt)),
            br#"{"protocol_version":2,"error":{"code":"NATIVE_LOGIN_UNAVAILABLE","public_class":"TEMPORARILY_UNAVAILABLE"},"attempt_ref":"0192b3c4-5d6e-7f80-9a1b-2c3d4e5f6a7b"}"#.as_slice(),
        ),
        (error.body_for(Some(attempt), 3, &[]), fixture),
        (recovery.body(Some(attempt), 3), fixture),
    ];
    let kinds = [
        "PoolTimeout",
        "PoolClosed",
        "Sqlstate",
        "Database",
        "Io(",
        "LockBusy",
        "Deadline",
        "Blocking",
        "Stale",
        "Mismatch",
        "Decode",
        "Encode",
        "Entropy",
        "Crypto",
        "Integrity",
        "Poisoned",
        "Storage",
    ];
    for (body, expected) in bodies {
        assert_eq!(body, expected);
        let text = String::from_utf8(body)?;
        assert!(!text.contains(".rs:"), "{text}");
        for kind in kinds {
            assert!(!text.contains(kind), "{kind} in {text}");
        }
    }
    eprintln!(
        "unavailable_cause_never_reaches_the_503_body duration: {:?}",
        started.elapsed()
    );
    db.close().await
}

#[tokio::test]
async fn signer_logs_the_witness_refusal_cause() -> TestResult {
    use crate::admission::{Error, GrantSigner, KeyringSigner};
    use std::sync::{Arc, Mutex};
    use tracing::{
        Event,
        field::{Field, Visit},
        instrument::WithSubscriber,
    };
    use tracing_subscriber::{
        Layer, Registry,
        layer::{Context, SubscriberExt},
    };

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<String>>);
    impl Visit for Capture {
        fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
            if field.name() == "error"
                && let Ok(mut output) = self.0.lock()
            {
                use std::fmt::Write;
                let _ = writeln!(output, "{value:?}");
            }
        }
    }
    impl Layer<Registry> for Capture {
        fn on_event(&self, event: &Event<'_>, _: Context<'_, Registry>) {
            event.record(&mut self.clone());
        }
    }

    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let registry = db.registry()?;
    let mut ring = ring()?;
    let key = ring.generate_next("witness-log")?;
    registry.publish(&key).await?;
    let signer = KeyringSigner::new(ring, registry);
    let namespace = crate::evidence::trust_state_namespace(ISSUER, PROFILE, "fresh_entry")
        .map_err(|_| "namespace")?;
    let held =
        crate::evidence::Witness::lock(&db.directory.0, &namespace).map_err(|_| "witness lock")?;
    let output = Capture::default();
    let subscriber = tracing_subscriber::registry().with(output.clone());
    let refused = signer.prepare().with_subscriber(subscriber).await;
    drop(held);
    assert_eq!(refused, Err(Error::Unavailable));
    signer.prepare().await?;
    let log = output.0.lock().map_err(|_| "trace buffer")?.clone();
    assert!(
        log.contains("LockBusy") && log.contains("keys/trust.rs:"),
        "{log}"
    );
    assert!(!log.contains(&namespace), "{log}");
    db.close().await
}
