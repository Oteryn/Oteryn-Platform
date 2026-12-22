//! Public-only registry shared with the existing native-evidence producer. State
//! witness advance precedes SQL commit; a witness-ahead ambiguity fails closed.
use super::{
    CauseKind, KeyError, KeyState, KeyStorage, Keyring, PublicKey, Scope, Settings, SigningTrust,
    TrustedKey, check_settings, sql, unavailable, valid_id,
};
use crate::evidence::{AsyncWitness, WitnessFault, trust_state_namespace};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sqlx::{PgConnection, PgPool, Postgres, Row, Transaction, postgres::PgRow};
use std::{collections::BTreeMap, path::PathBuf};
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct PublicTrustRegistry {
    deadline: Option<tokio::time::Instant>,
    pool: PgPool,
    settings: Settings,
    scope: Scope,
    witness_directory: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionKeyAction {
    Stage,
    Activate,
    Retire,
    Revoke,
}

/// A bounded self-check cache. Refresh before every signing operation (no later
/// than 5 seconds); a stale snapshot cannot authorize signing or key destruction.
#[derive(Debug, Clone)]
pub struct TrustSnapshot {
    scope: Scope,
    purpose: String,
    observed_at: u64,
    keys: BTreeMap<String, TrustedKey>,
}
impl TrustSnapshot {
    pub(crate) fn observed_at(&self) -> u64 {
        self.observed_at
    }
    /// A fresh-scope snapshot without a registry, for signer tests.
    #[cfg(test)]
    pub(crate) fn fixed(
        settings: &Settings,
        observed_at: u64,
        trusted: &[&PublicKey],
    ) -> Result<Self, KeyError> {
        let mut keys = BTreeMap::new();
        for key in trusted {
            keys.insert(
                key.key_id.clone(),
                TrustedKey {
                    public_key: decode_key(&key.public_key)?,
                    trusted_since: 0,
                },
            );
        }
        Ok(Self {
            scope: Scope::Fresh,
            purpose: settings.key_purpose.clone(),
            observed_at,
            keys,
        })
    }
}
impl SigningTrust for TrustSnapshot {
    fn trusted_key(
        &self,
        issuer: &str,
        profile: &str,
        purpose: &str,
        kid: &str,
        now: u64,
    ) -> Result<Option<TrustedKey>, KeyError> {
        if issuer != self.scope.issuer()
            || profile != self.scope.profile()
            || purpose != self.purpose
        {
            return Err(unavailable(CauseKind::Mismatch));
        }
        if now < self.observed_at || now - self.observed_at >= 5 {
            return Err(unavailable(CauseKind::Stale));
        }
        Ok(self.keys.get(kid).copied())
    }
}
impl PublicTrustRegistry {
    pub fn new(
        pool: PgPool,
        settings: Settings,
        witness_directory: PathBuf,
    ) -> Result<Self, KeyError> {
        Self::new_scoped(pool, settings, Scope::Fresh, witness_directory)
    }
    /// `new` for the trust scope `scope` (§19.5).
    pub fn new_scoped(
        pool: PgPool,
        settings: Settings,
        scope: Scope,
        witness_directory: PathBuf,
    ) -> Result<Self, KeyError> {
        check_settings(&settings)?;
        scope.check(&settings)?;
        if !witness_directory.is_absolute() {
            return Err(KeyError::BadInput);
        }
        Ok(Self {
            deadline: None,
            pool,
            settings,
            scope,
            witness_directory,
        })
    }
    /// Applies the caller's single deadline to server-side statement and lock
    /// waits too; transaction-local settings never leak into pooled sessions.
    pub fn with_deadline(mut self, deadline: tokio::time::Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }
    async fn bound_waits(&self, connection: &mut PgConnection) -> Result<(), KeyError> {
        if let Some(deadline) = self.deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(unavailable(CauseKind::Deadline));
            }
            let milliseconds = remaining.as_millis().saturating_add(1);
            sqlx::query("SELECT set_config('statement_timeout', $1, true), set_config('lock_timeout', $1, true)")
                .bind(format!("{milliseconds}ms"))
                .execute(connection).await.map_err(|e| sql(&e))?;
        }
        Ok(())
    }
    async fn witness(&self) -> Result<(String, AsyncWitness), KeyError> {
        check_settings(&self.settings)?;
        let namespace = trust_state_namespace(
            self.scope.issuer(),
            self.scope.profile(),
            &self.settings.key_purpose,
        )
        .map_err(|_| unavailable(CauseKind::Integrity))?;
        let witness = AsyncWitness::lock_detailed(&self.witness_directory, &namespace)
            .await
            .map_err(|fault| witness_fault(&fault))?;
        Ok((namespace, witness))
    }

    /// Update fresh admission custody under its exclusive storage lock. The
    /// operator entry point supplies the environment and feature gate.
    pub async fn update_admission_key<S: KeyStorage>(
        &self,
        ring: &mut Keyring<S>,
        action: AdmissionKeyAction,
        kid: &str,
    ) -> Result<(KeyState, PublicKey), KeyError> {
        if !valid_id(kid) || self.scope != Scope::Fresh || ring.live.scope != self.scope {
            return Err(KeyError::BadInput);
        }
        ring.enabled()?;
        if ring.live.settings.key_purpose != self.settings.key_purpose {
            return Err(KeyError::InvalidState);
        }
        if action == AdmissionKeyAction::Stage {
            match ring.state(kid) {
                None => {
                    // Validate the reservation and capacity under the registry
                    // lock before persisting new private material.
                    self.publish_with(kid, None, || Ok(ring.generate_next(kid)?.public_key))
                        .await?;
                }
                Some(KeyState::Next) => self.publish(&custody_public_key(ring, kid)?).await?,
                _ => return Err(KeyError::InvalidState),
            }
            return Ok((KeyState::Next, custody_public_key(ring, kid)?));
        }

        let state = ring.record(kid)?.state;
        let key = custody_public_key(ring, kid)?;
        if action == AdmissionKeyAction::Activate {
            let snapshot = self.snapshot().await?;
            if state == KeyState::Active {
                ring.live
                    .check_trust(ring.record(kid)?, snapshot.observed_at, &snapshot)?;
            } else {
                ring.activate(kid, snapshot.observed_at, &snapshot)?;
            }
            return Ok((KeyState::Active, key));
        }

        let emergency = action == AdmissionKeyAction::Revoke;
        if !emergency && state != KeyState::Retired {
            let boundary = ring.retire_after(kid)?;
            let mut connection = self.pool.acquire().await.map_err(|e| sql(&e))?;
            if database_seconds(&mut connection).await? < boundary {
                return Err(KeyError::TooEarly);
            }
        }
        // Public trust goes first. If the process stops after SQL commits,
        // the same revocation succeeds again and the seed can be removed.
        self.revoke_inner(kid, Some((&key, state))).await?;
        if state != KeyState::Retired {
            let snapshot = self.snapshot().await?;
            ring.retire(kid, snapshot.observed_at, &snapshot, emergency)?;
        }
        Ok((KeyState::Retired, key))
    }

    /// Idempotent publication binds a never-reused id to one public key forever.
    /// No private material is accepted by this API.
    pub async fn publish(&self, key: &PublicKey) -> Result<(), KeyError> {
        self.publish_with(&key.key_id, Some(&key.public_key), || {
            Ok(key.public_key.clone())
        })
        .await
    }
    async fn publish_with(
        &self,
        kid: &str,
        encoded: Option<&str>,
        generate: impl FnOnce() -> Result<String, KeyError>,
    ) -> Result<(), KeyError> {
        let decoded = encoded.map(decode_key).transpose()?;
        if !valid_id(kid) {
            return Err(KeyError::BadInput);
        }
        let (namespace, witness) = self.witness().await?;
        let mut tx = self.pool.begin().await.map_err(|e| sql(&e))?;
        self.bound_waits(&mut tx).await?;
        // One transaction lock for both scopes, including their first publication.
        sqlx::query("SELECT pg_advisory_xact_lock(715110005)")
            .execute(&mut *tx)
            .await
            .map_err(|e| sql(&e))?;
        let (id, revision) = self
            .lock_write_profile(&mut tx, &namespace, &witness, true)
            .await?;
        self.check_key_reuse(&mut tx, id, kid, encoded).await?;
        let existing = sqlx::query("SELECT public_key, trusted FROM native_game_signing_trust_key_versions WHERE profile_id=$1 AND key_id=$2 ORDER BY key_revision DESC LIMIT 1")
            .bind(id).bind(kid).fetch_optional(&mut *tx).await.map_err(|e| sql(&e))?;
        if let Some(row) = existing {
            let stored: String = row
                .try_get("public_key")
                .map_err(|_| unavailable(CauseKind::Decode))?;
            return if row
                .try_get::<bool, _>("trusted")
                .map_err(|_| unavailable(CauseKind::Decode))?
                && Some(decode_key(&stored)?) == decoded
            {
                Ok(())
            } else {
                Err(KeyError::InvalidState)
            };
        }
        let trusted_count: i64 = sqlx::query_scalar("SELECT count(*) FROM (SELECT DISTINCT ON (key_id) trusted FROM native_game_signing_trust_key_versions WHERE profile_id=$1 ORDER BY key_id, key_revision DESC) latest WHERE trusted")
            .bind(id).fetch_one(&mut *tx).await.map_err(|e| sql(&e))?;
        if trusted_count >= 2 {
            return Err(KeyError::InvalidState);
        }
        let generated;
        let public_key = match encoded {
            Some(key) => key,
            None => {
                generated = generate()?;
                self.check_key_reuse(&mut tx, id, kid, Some(&generated))
                    .await?;
                &generated
            }
        };
        let rebound: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM native_game_signing_trust_key_versions WHERE profile_id=$1 AND public_key=$2)")
            .bind(id).bind(public_key).fetch_one(&mut *tx).await.map_err(|e| sql(&e))?;
        if rebound {
            return Err(KeyError::InvalidState);
        }
        sqlx::query("INSERT INTO native_game_signing_trust_key_versions (profile_id,key_id,key_revision,public_key,trusted,trusted_at) VALUES ($1,$2,1,$3,true,clock_timestamp())")
            .bind(id).bind(kid).bind(public_key).execute(&mut *tx).await.map_err(|e| sql(&e))?;
        self.commit_revision(tx, &namespace, &witness, id, revision)
            .await
    }

    async fn lock_write_profile(
        &self,
        tx: &mut PgConnection,
        namespace: &str,
        witness: &AsyncWitness,
        create: bool,
    ) -> Result<(Uuid, i64), KeyError> {
        let profile = sqlx::query("SELECT id, issuer_revision, revoked_at IS NOT NULL AS revoked FROM native_game_signing_trust_profiles WHERE issuer=$1 AND profile=$2 AND key_purpose=$3 ORDER BY profile_version DESC LIMIT 1 FOR UPDATE")
            .bind(self.scope.issuer()).bind(self.scope.profile()).bind(&self.settings.key_purpose).fetch_optional(&mut *tx).await.map_err(|e| sql(&e))?;
        let floor = witness
            .floor_detailed(namespace)
            .await
            .map_err(|fault| witness_fault(&fault))?;
        if let Some(row) = profile {
            let revision: i64 = row
                .try_get("issuer_revision")
                .map_err(|_| unavailable(CauseKind::Decode))?;
            let revoked: bool = row
                .try_get("revoked")
                .map_err(|_| unavailable(CauseKind::Decode))?;
            if revoked || revision <= 0 || floor != Some(revision) {
                return Err(KeyError::InvalidState);
            }
            Ok((
                row.try_get::<Uuid, _>("id")
                    .map_err(|_| unavailable(CauseKind::Decode))?,
                revision,
            ))
        } else {
            if !create || floor.is_some() {
                return Err(KeyError::InvalidState);
            }
            let id = Uuid::now_v7();
            sqlx::query("INSERT INTO native_game_signing_trust_profiles (id,issuer,profile,key_purpose,profile_version,issuer_revision) VALUES ($1,$2,$3,$4,1,1)")
                .bind(id).bind(self.scope.issuer()).bind(self.scope.profile()).bind(&self.settings.key_purpose).execute(&mut *tx).await.map_err(|e| sql(&e))?;
            Ok((id, 0))
        }
    }

    async fn check_key_reuse(
        &self,
        tx: &mut PgConnection,
        id: Uuid,
        kid: &str,
        public_key: Option<&str>,
    ) -> Result<(), KeyError> {
        // §19.5: a kid or key pair is never published in both scopes.
        let reused: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM native_game_signing_trust_key_versions k JOIN native_game_signing_trust_profiles p ON p.id=k.profile_id WHERE p.id<>$5 AND ((p.issuer=$1 AND p.profile=$2 AND p.key_purpose=$3 AND k.key_id=$4) OR (p.issuer<>$1 AND (k.key_id=$4 OR k.public_key=$6))))")
            .bind(self.scope.issuer()).bind(self.scope.profile()).bind(&self.settings.key_purpose).bind(kid).bind(id).bind(public_key).fetch_one(tx).await.map_err(|e| sql(&e))?;
        if reused {
            Err(KeyError::InvalidState)
        } else {
            Ok(())
        }
    }

    async fn commit_revision(
        &self,
        mut tx: Transaction<'_, Postgres>,
        namespace: &str,
        witness: &AsyncWitness,
        id: Uuid,
        revision: i64,
    ) -> Result<(), KeyError> {
        let next = revision.checked_add(1).ok_or(KeyError::InvalidState)?;
        sqlx::query("UPDATE native_game_signing_trust_profiles SET issuer_revision=$2, updated_at=clock_timestamp() WHERE id=$1")
            .bind(id).bind(next).execute(&mut *tx).await.map_err(|e| sql(&e))?;
        witness
            .advance_detailed(namespace, next)
            .await
            .map_err(|fault| witness_fault(&fault))?;
        tx.commit().await.map_err(|e| sql(&e))
    }
    /// Immediate terminal revocation; key destruction is a separate custody step.
    pub async fn revoke(&self, kid: &str) -> Result<(), KeyError> {
        self.revoke_inner(kid, None).await
    }

    async fn revoke_inner(
        &self,
        kid: &str,
        custody: Option<(&PublicKey, KeyState)>,
    ) -> Result<(), KeyError> {
        if !valid_id(kid) {
            return Err(KeyError::BadInput);
        }
        let (namespace, witness) = self.witness().await?;
        let mut tx = self.pool.begin().await.map_err(|e| sql(&e))?;
        self.bound_waits(&mut tx).await?;
        let staged = custody.filter(|(_, state)| *state == KeyState::Next);
        if staged.is_some() {
            sqlx::query("SELECT pg_advisory_xact_lock(715110005)")
                .execute(&mut *tx)
                .await
                .map_err(|e| sql(&e))?;
        }
        let (id, revision) = self
            .lock_write_profile(&mut tx, &namespace, &witness, staged.is_some())
            .await?;
        let key = sqlx::query("SELECT key_revision, public_key, trusted FROM native_game_signing_trust_key_versions WHERE profile_id=$1 AND key_id=$2 ORDER BY key_revision DESC LIMIT 1")
            .bind(id).bind(kid).fetch_optional(&mut *tx).await.map_err(|e| sql(&e))?;
        let Some(key) = key else {
            let (key, _) = staged.ok_or(KeyError::InvalidState)?;
            self.check_key_reuse(&mut tx, id, kid, Some(&key.public_key))
                .await?;
            // An interrupted stage may have persisted Next before publishing
            // it. Reserve the id as untrusted without ever exposing it.
            sqlx::query("INSERT INTO native_game_signing_trust_key_versions (profile_id,key_id,key_revision,public_key,trusted,trusted_at,revoked_at) VALUES ($1,$2,1,$3,false,statement_timestamp(),statement_timestamp())")
                .bind(id).bind(kid).bind(&key.public_key).execute(&mut *tx).await.map_err(|e| sql(&e))?;
            return self
                .commit_revision(tx, &namespace, &witness, id, revision)
                .await;
        };
        if let Some((expected, _)) = custody {
            let encoded: String = key
                .try_get("public_key")
                .map_err(|_| unavailable(CauseKind::Decode))?;
            if expected.public_key != encoded {
                return Err(KeyError::InvalidState);
            }
        }
        if !key
            .try_get::<bool, _>("trusted")
            .map_err(|_| unavailable(CauseKind::Decode))?
        {
            return Ok(());
        }
        if custody.is_some_and(|(_, state)| state == KeyState::Retired) {
            return Err(KeyError::InvalidState);
        }
        let key_revision: i64 = key
            .try_get("key_revision")
            .map_err(|_| unavailable(CauseKind::Decode))?;
        if key_revision <= 0 {
            return Err(KeyError::InvalidState);
        }
        sqlx::query("INSERT INTO native_game_signing_trust_key_versions (profile_id,key_id,key_revision,public_key,trusted,trusted_at,revoked_at) SELECT profile_id,key_id,key_revision+1,public_key,false,trusted_at,clock_timestamp() FROM native_game_signing_trust_key_versions WHERE profile_id=$1 AND key_id=$2 AND key_revision=$3")
            .bind(id).bind(kid).bind(key_revision).execute(&mut *tx).await.map_err(|e| sql(&e))?;
        self.commit_revision(tx, &namespace, &witness, id, revision)
            .await
    }
    /// Public trust is exposed to Game by the existing ReadFreshSigningTrustV1
    /// producer, which reads these same immutable rows and retained state witness.
    pub async fn snapshot(&self) -> Result<TrustSnapshot, KeyError> {
        let mut tx = self.pool.begin().await.map_err(|e| sql(&e))?;
        self.snapshot_in(&mut tx).await
    }
    pub(crate) async fn snapshot_in(
        &self,
        tx: &mut PgConnection,
    ) -> Result<TrustSnapshot, KeyError> {
        let (namespace, witness) = self.witness().await?;
        self.bound_waits(tx).await?;
        let row = sqlx::query("SELECT id, issuer_revision, revoked_at IS NOT NULL AS revoked FROM native_game_signing_trust_profiles WHERE issuer=$1 AND profile=$2 AND key_purpose=$3 ORDER BY profile_version DESC LIMIT 1 FOR UPDATE")
            .bind(self.scope.issuer()).bind(self.scope.profile()).bind(&self.settings.key_purpose).fetch_optional(&mut *tx).await.map_err(|e| sql(&e))?.ok_or(KeyError::InvalidState)?;
        let revision: i64 = row
            .try_get("issuer_revision")
            .map_err(|_| unavailable(CauseKind::Decode))?;
        if revision <= 0
            || witness
                .floor_detailed(&namespace)
                .await
                .map_err(|fault| witness_fault(&fault))?
                != Some(revision)
        {
            return Err(KeyError::InvalidState);
        }
        let id: Uuid = row
            .try_get("id")
            .map_err(|_| unavailable(CauseKind::Decode))?;
        let revoked: bool = row
            .try_get("revoked")
            .map_err(|_| unavailable(CauseKind::Decode))?;
        let rows = latest_trusted(tx, id).await?;
        let mut keys = BTreeMap::new();
        for row in rows {
            if !revoked
                && row
                    .try_get::<bool, _>("trusted")
                    .map_err(|_| unavailable(CauseKind::Decode))?
            {
                let encoded: String = row
                    .try_get("public_key")
                    .map_err(|_| unavailable(CauseKind::Decode))?;
                let since: i64 = row
                    .try_get("trusted_since")
                    .map_err(|_| unavailable(CauseKind::Decode))?;
                keys.insert(
                    row.try_get("key_id")
                        .map_err(|_| unavailable(CauseKind::Decode))?,
                    TrustedKey {
                        public_key: decode_key(&encoded)?,
                        trusted_since: u64::try_from(since).map_err(|_| KeyError::InvalidState)?,
                    },
                );
            }
        }
        if keys.len() > 2 {
            return Err(KeyError::InvalidState);
        }
        Ok(TrustSnapshot {
            scope: self.scope,
            purpose: self.settings.key_purpose.clone(),
            observed_at: database_seconds(tx).await?,
            keys,
        })
    }
}

fn custody_public_key<S: KeyStorage>(ring: &Keyring<S>, kid: &str) -> Result<PublicKey, KeyError> {
    let record = ring.record(kid)?;
    Ok(PublicKey {
        key_id: kid.to_owned(),
        public_key: URL_SAFE_NO_PAD.encode(record.public_key),
    })
}

async fn database_seconds(connection: &mut PgConnection) -> Result<u64, KeyError> {
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
            .fetch_one(connection)
            .await
            .map_err(|e| sql(&e))?;
    u64::try_from(now).map_err(|_| KeyError::InvalidState)
}
/// The witness fault as an `Unavailable` cause at the caller's source line.
#[track_caller]
fn witness_fault(fault: &WitnessFault) -> KeyError {
    unavailable(fault.cause_kind())
}
pub(super) fn decode_key(encoded: &str) -> Result<[u8; 32], KeyError> {
    let bytes = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| KeyError::BadInput)?;
    if URL_SAFE_NO_PAD.encode(&bytes) != encoded {
        return Err(KeyError::BadInput);
    }
    bytes.try_into().map_err(|_| KeyError::BadInput)
}

/// Fetch at most two trusted keys plus an overflow witness; retired history stays in SQL.
pub(super) async fn latest_trusted(
    tx: &mut PgConnection,
    id: Uuid,
) -> Result<Vec<PgRow>, KeyError> {
    sqlx::query("SELECT key_id, public_key, trusted, trusted_since FROM (SELECT DISTINCT ON (key_id) key_id, public_key, trusted, ceil(extract(epoch FROM trusted_at))::bigint AS trusted_since FROM native_game_signing_trust_key_versions WHERE profile_id=$1 ORDER BY key_id, key_revision DESC) latest WHERE trusted LIMIT 3")
            .bind(id).fetch_all(tx).await.map_err(|e| sql(&e))
}
