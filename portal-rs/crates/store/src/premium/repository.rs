//! Parameterized PostgreSQL storage; ledger entries and audit are append-only.
use super::*;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool, Row};
use std::sync::Arc;
use time::OffsetDateTime;

/// A [`Mutation`] whose reason is already reduced to SHA-256 of its trimmed text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DigestMutation {
    pub account: Uuid,
    pub request: Uuid,
    pub change: Change,
    pub reason_sha256: [u8; 32],
}
/// Proof that this process runs with `OTERYN_ENV=testing`, which the testing-only
/// Premium seed requires: only [`TestingSeed::from_env`] makes one in a deployed
/// build, so the seed fails closed in every other environment.
#[cfg(any(test, feature = "testing-seed"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TestingSeed(());
#[cfg(any(test, feature = "testing-seed"))]
impl TestingSeed {
    /// `Some` only when the process environment has `OTERYN_ENV=testing`.
    pub fn from_env() -> Option<Self> {
        Self::from_environment(std::env::var("OTERYN_ENV").ok().as_deref())
    }
    pub(crate) fn from_environment(environment: Option<&str>) -> Option<Self> {
        (environment == Some("testing")).then_some(Self(()))
    }
    /// Test builds only: tests cannot set `OTERYN_ENV` in their own process.
    #[cfg(any(test, feature = "test-support"))]
    pub fn assume_testing() -> Self {
        Self(())
    }
}

#[derive(Debug, Clone)]
pub struct Ledger {
    pool: PgPool,
    accounts: Arc<dyn Accounts>,
    enabled: bool,
}
impl Ledger {
    /// Activation is explicit and defaults off in deployment configuration.
    pub fn new(pool: PgPool, accounts: Arc<dyn Accounts>, enabled: bool) -> Self {
        Self {
            pool,
            accounts,
            enabled,
        }
    }
    async fn lock(&self, connection: &mut PgConnection, account: Uuid) -> Result<i64, Error> {
        if !self.enabled {
            return Err(Error::Disabled);
        }
        if account.get_version_num() != 7 || account.get_variant() != uuid::Variant::RFC4122 {
            return Err(Error::Invalid);
        }
        match self.accounts.state(account, connection).await? {
            AccountState::Known => (),
            AccountState::Unknown => return Err(Error::UnknownAccount),
            AccountState::Ambiguous => return Err(Error::Unavailable),
        }
        sqlx::query("INSERT INTO premium_authority(account_id) VALUES ($1) ON CONFLICT DO NOTHING")
            .bind(account)
            .execute(&mut *connection)
            .await?;
        let revision: i64 = sqlx::query_scalar(
            "SELECT authority_revision FROM premium_authority WHERE account_id=$1 FOR UPDATE",
        )
        .bind(account)
        .fetch_one(&mut *connection)
        .await?;
        if !(0..=MAX_REVISION).contains(&revision) {
            return Err(Error::Unavailable);
        }
        Ok(revision)
    }
    pub async fn mutate(
        &self,
        operator: &Operator,
        mutation: &Mutation,
    ) -> Result<Entitlement, Error> {
        if !self.enabled {
            return Err(Error::Disabled);
        }
        if !operator.confirmed_mfa || operator.permission != "products.premium.manage" {
            return Err(Error::Denied);
        }
        let reason = mutation.reason.trim();
        if !(10..=500).contains(&reason.chars().count())
            || mutation.request.is_nil()
            || operator.actor.get_version_num() != 7
            || operator.actor.get_variant() != uuid::Variant::RFC4122
            || matches!(mutation.change, Change::Grant(days) if !(1..=366).contains(&days))
        {
            return Err(Error::Invalid);
        }
        let hash = Sha256::digest(reason.as_bytes()).to_vec();
        let (kind, days) = match mutation.change {
            Change::Grant(days) => ("GRANT", Some(i32::from(days))),
            Change::Revoke => ("REVOKE", None),
        };
        oteryn_db::transaction::run_transaction(&self.pool, async |tx| {
            // Identity/authority rows precede request serialization, including when
            // the staff caller already retains its ordered account set and RBAC.
            self.lock(tx.connection().await?, mutation.account).await?;
            let tx = tx.connection().await?;
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 27))")
                .bind(mutation.request.to_string())
                .execute(&mut *tx)
                .await?;
            if let Some(row) = sqlx::query("SELECT * FROM premium_ledger WHERE request_id=$1")
                .bind(mutation.request)
                .fetch_optional(&mut *tx)
                .await?
            {
                if row.try_get::<Uuid, _>("account_id")? != mutation.account
                    || row.try_get::<Uuid, _>("actor_id")? != operator.actor
                    || row.try_get::<String, _>("event_type")? != kind
                    || row.try_get::<Option<i32>, _>("duration_days")? != days
                    || row.try_get::<Vec<u8>, _>("reason_sha256")? != hash
                {
                    return Err(Error::Conflict);
                }
                return recorded(&row);
            }
            let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
                .fetch_one(&mut *tx)
                .await?;
            let last: Option<OffsetDateTime> =
                sqlx::query_scalar("SELECT last_issued_at FROM premium_authority WHERE account_id=$1")
                    .bind(mutation.account)
                    .fetch_one(&mut *tx)
                    .await?;
            if last.is_some_and(|last| last.unix_timestamp() > now.unix_timestamp()) {
                return Err(Error::Unavailable);
            }
            let existing = current(&mut *tx, mutation.account).await?;
            if existing
                .as_ref()
                .is_some_and(|value| value.from > now.unix_timestamp())
            {
                return Err(Error::Unavailable);
            }
            let next = transition(existing.as_ref(), mutation.change, now.unix_timestamp())?;
            // The sum of deltas is the current interval's duration. Expired or revoked
            // time is cancelled when restarting; revocation removes the remainder.
            let previous_duration = existing.as_ref().map_or(0, |e| e.until - e.from);
            let delta = next.until - next.from - previous_duration;
            sqlx::query("INSERT INTO premium_ledger(request_id, account_id, actor_id, event_type, duration_days, reason_sha256, entitlement_id, lifecycle_revision, delta_seconds, effective_from, effective_until) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)")
                .bind(mutation.request).bind(mutation.account).bind(operator.actor).bind(kind).bind(days).bind(hash)
                .bind(next.id).bind(next.revision).bind(delta).bind(timestamp(next.from)?).bind(timestamp(next.until)?)
                .execute(&mut *tx).await?;
            sqlx::query("INSERT INTO premium_audit(request_id,actor_id,account_id,event_name) VALUES ($1,$2,$3,$4)")
                .bind(mutation.request).bind(operator.actor).bind(mutation.account)
                .bind(if kind == "GRANT" { "products.premium_granted" } else { "products.premium_revoked" })
                .execute(&mut *tx).await?;
            Ok(next)
        })
        .await
    }
    /// Uses the caller transaction; the caller must roll back on any error.
    pub async fn mutate_in(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        operator: &Operator,
        mutation: &Mutation,
    ) -> Result<Entitlement, Error> {
        if !self.enabled {
            return Err(Error::Disabled);
        }
        if !operator.confirmed_mfa || operator.permission != "products.premium.manage" {
            return Err(Error::Denied);
        }
        self.authorized_in(tx, operator.actor, mutation).await
    }
    /// [`Self::mutate_in`] for a caller that keeps only SHA-256 of the trimmed
    /// reason, such as a staff request approved later. The ledger records the
    /// same digest the plaintext entry records for that reason.
    pub async fn mutate_digest_in(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        operator: &Operator,
        mutation: &DigestMutation,
    ) -> Result<Entitlement, Error> {
        if !self.enabled {
            return Err(Error::Disabled);
        }
        if !operator.confirmed_mfa || operator.permission != "products.premium.manage" {
            return Err(Error::Denied);
        }
        self.digest_in(tx, operator.actor, mutation).await
    }
    /// A durable campaign award is the authority for this server-side grant.
    /// No browser or staff privilege can supply an arbitrary duration here.
    pub async fn grant_referral_in(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        request: Uuid,
    ) -> Result<Entitlement, Error> {
        if !self.enabled {
            return Err(Error::Disabled);
        }
        let row = sqlx::query("SELECT account_id,amount FROM referral_campaign_rewards WHERE id=$1 AND kind='premium' AND EXISTS(SELECT 1 FROM referral_campaign_settings WHERE enabled) FOR UPDATE")
            .bind(request).fetch_optional(&mut **tx).await?.ok_or(Error::Denied)?;
        let account: Uuid = row.try_get("account_id")?;
        let days: i32 = row.try_get("amount")?;
        if !matches!(days, 5 | 10) {
            return Err(Error::Denied);
        }
        self.authorized_in(
            tx,
            account,
            &Mutation {
                account,
                request,
                change: Change::Grant(days as u16),
                reason: "Returning friend premium reward".into(),
            },
        )
        .await
    }
    /// An earned season pass reward is the authority for this grant: the caller
    /// names the reward and the stored row gives the days. The request identity
    /// is fixed by account, season, reward and track, so a repeat returns the
    /// first grant. The result pairs that identity with the entitlement.
    pub async fn grant_pass_in(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        account: Uuid,
        season: Uuid,
        reward: Uuid,
    ) -> Result<(Uuid, Entitlement), Error> {
        if !self.enabled {
            return Err(Error::Disabled);
        }
        let row = sqlx::query("SELECT r.track,r.premium_days FROM pass_progress p JOIN pass_rewards r ON r.season_id=p.season_id WHERE p.account_id=$1 AND p.season_id=$2 AND r.id=$3 AND r.kind='PREMIUM_TIME' AND p.xp>=r.xp AND (r.track='free' OR (r.track='paid' AND p.paid)) FOR UPDATE OF p")
            .bind(account).bind(season).bind(reward).fetch_optional(&mut **tx).await?.ok_or(Error::Denied)?;
        let track: String = row.try_get("track")?;
        let days: i32 = row.try_get("premium_days")?;
        if !(1..=PASS_REWARD_MAX_DAYS).contains(&days) {
            return Err(Error::Denied);
        }
        let request = pass_request(account, season, reward, &track);
        let entitlement = self
            .authorized_in(
                tx,
                account,
                &Mutation {
                    account,
                    request,
                    change: Change::Grant(u16::try_from(days).map_err(|_| Error::Denied)?),
                    reason: format!("season-pass:{season}:{reward}"),
                },
            )
            .await?;
        Ok((request, entitlement))
    }
    /// A Premium scroll used in the game: its receipt is the request identity. The
    /// receipt lock and the stored decision belong to [`super::scroll_grants`].
    /// `Horizon` means that too many days are left; it and `UnknownAccount` leave
    /// the ledger unchanged.
    pub(super) async fn grant_scroll_in(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        account: Uuid,
        receipt: Uuid,
        days: u16,
    ) -> Result<(), Error> {
        self.lock(tx, account).await?;
        let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&mut **tx)
            .await?;
        let now = now.unix_timestamp();
        if current(tx, account).await?.is_some_and(|value| {
            value.classify(now) == "ACTIVE"
                && (value.until - now) / 86400 > scroll_grants::DAYS_LEFT_MAX
        }) {
            return Err(Error::Horizon);
        }
        self.authorized_in(
            tx,
            account,
            &Mutation {
                account,
                request: receipt,
                change: Change::Grant(days),
                reason: format!("premium-scroll:{receipt}"),
            },
        )
        .await
        .map(|_| ())
    }
    pub(crate) fn enabled(&self) -> bool {
        self.enabled
    }

    pub(crate) async fn grant_store_purchase_in(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        account: Uuid,
        request: Uuid,
        days: u16,
    ) -> Result<Entitlement, Error> {
        let purchase: Uuid = sqlx::query_scalar("SELECT o.purchase_request_id FROM store_fulfilment_units u JOIN store_order_lines l USING(line_id) JOIN store_orders o USING(order_id) WHERE u.entitlement_id=$1 AND u.account_id=$2 AND u.unit_kind='PREMIUM_TIME' AND u.quantity=$3")
            .bind(request).bind(account).bind(i32::from(days)).fetch_optional(&mut **tx).await?.ok_or(Error::Denied)?;
        self.authorized_in(
            tx,
            account,
            &Mutation {
                account,
                request,
                change: Change::Grant(days),
                reason: format!("store-purchase:{purchase}"),
            },
        )
        .await
    }

    /// Testing-only seed (`oteryn-portal seed loyalty`); `_testing` proves
    /// `OTERYN_ENV=testing` ([`TestingSeed`]). Record `days` of Premium time already consumed,
    /// as one expired GRANT ending now, so the loyalty stream counts them at
    /// once. Only an account without Premium history takes it; a rerun with the
    /// same actor, days and reason returns the recorded entitlement, anything
    /// else is a conflict. A later real grant restarts the same entitlement.
    #[cfg(any(test, feature = "testing-seed"))]
    pub async fn grant_consumed_for_testing(
        &self,
        _testing: TestingSeed,
        actor: Uuid,
        account: Uuid,
        days: u16,
        reason: &str,
    ) -> Result<Entitlement, Error> {
        if !self.enabled {
            return Err(Error::Disabled);
        }
        let reason = reason.trim();
        if !(10..=500).contains(&reason.chars().count())
            || actor.get_version_num() != 7
            || actor.get_variant() != uuid::Variant::RFC4122
            || !(1..=366).contains(&days)
        {
            return Err(Error::Invalid);
        }
        let hash = Sha256::digest(reason.as_bytes()).to_vec();
        oteryn_db::transaction::run_transaction(&self.pool, async |tx| {
            let tx = tx.connection().await?;
            self.lock(&mut *tx, account).await?;
            let rows = sqlx::query(
                "SELECT * FROM premium_ledger WHERE account_id=$1 ORDER BY lifecycle_revision LIMIT 2",
            )
            .bind(account)
            .fetch_all(&mut *tx)
            .await?;
            if let Some(row) = rows.first() {
                if rows.len() != 1
                    || row.try_get::<Uuid, _>("actor_id")? != actor
                    || row.try_get::<String, _>("event_type")? != "GRANT"
                    || row.try_get::<Option<i32>, _>("duration_days")? != Some(i32::from(days))
                    || row.try_get::<Vec<u8>, _>("reason_sha256")? != hash
                {
                    return Err(Error::Conflict);
                }
                return recorded(row);
            }
            let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
                .fetch_one(&mut *tx)
                .await?;
            let until = now.unix_timestamp();
            let last: Option<OffsetDateTime> =
                sqlx::query_scalar("SELECT last_issued_at FROM premium_authority WHERE account_id=$1")
                    .bind(account)
                    .fetch_one(&mut *tx)
                    .await?;
            if last.is_some_and(|last| last.unix_timestamp() > until) {
                return Err(Error::Unavailable);
            }
            let delta = i64::from(days) * 86400;
            let next = Entitlement {
                id: Uuid::now_v7(),
                revoked: false,
                revision: 1,
                from: until.checked_sub(delta).ok_or(Error::Unavailable)?,
                until,
            };
            next.validate()?;
            let request = Uuid::now_v7();
            sqlx::query("INSERT INTO premium_ledger(request_id, account_id, actor_id, event_type, duration_days, reason_sha256, entitlement_id, lifecycle_revision, delta_seconds, effective_from, effective_until) VALUES ($1,$2,$3,'GRANT',$4,$5,$6,1,$7,$8,$9)")
                .bind(request).bind(account).bind(actor).bind(i32::from(days)).bind(&hash)
                .bind(next.id).bind(delta).bind(timestamp(next.from)?).bind(timestamp(next.until)?)
                .execute(&mut *tx).await?;
            sqlx::query("INSERT INTO premium_audit(request_id,actor_id,account_id,event_name) VALUES ($1,$2,$3,'products.premium_granted')")
                .bind(request).bind(actor).bind(account)
                .execute(&mut *tx).await?;
            Ok(next)
        })
        .await
    }

    async fn authorized_in(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        actor: Uuid,
        mutation: &Mutation,
    ) -> Result<Entitlement, Error> {
        let reason = mutation.reason.trim();
        if !(10..=500).contains(&reason.chars().count()) {
            return Err(Error::Invalid);
        }
        self.digest_in(
            tx,
            actor,
            &DigestMutation {
                account: mutation.account,
                request: mutation.request,
                change: mutation.change,
                reason_sha256: Sha256::digest(reason.as_bytes()).into(),
            },
        )
        .await
    }
    async fn digest_in(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        actor: Uuid,
        mutation: &DigestMutation,
    ) -> Result<Entitlement, Error> {
        if mutation.request.is_nil()
            || actor.get_version_num() != 7
            || actor.get_variant() != uuid::Variant::RFC4122
            || matches!(mutation.change, Change::Grant(days) if !(1..=366).contains(&days))
        {
            return Err(Error::Invalid);
        }
        let hash = mutation.reason_sha256.as_slice();
        let (kind, days) = match mutation.change {
            Change::Grant(days) => ("GRANT", Some(i32::from(days))),
            Change::Revoke => ("REVOKE", None),
        };
        // Identity/authority rows precede request serialization, including when
        // the staff caller already retains its ordered account set and RBAC.
        self.lock(tx, mutation.account).await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 27))")
            .bind(mutation.request.to_string())
            .execute(&mut **tx)
            .await?;
        if let Some(row) = sqlx::query("SELECT * FROM premium_ledger WHERE request_id=$1")
            .bind(mutation.request)
            .fetch_optional(&mut **tx)
            .await?
        {
            if row.try_get::<Uuid, _>("account_id")? != mutation.account
                || row.try_get::<Uuid, _>("actor_id")? != actor
                || row.try_get::<String, _>("event_type")? != kind
                || row.try_get::<Option<i32>, _>("duration_days")? != days
                || row.try_get::<Vec<u8>, _>("reason_sha256")? != hash
            {
                return Err(Error::Conflict);
            }
            let result = recorded(&row)?;
            return Ok(result);
        }
        let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&mut **tx)
            .await?;
        let last: Option<OffsetDateTime> =
            sqlx::query_scalar("SELECT last_issued_at FROM premium_authority WHERE account_id=$1")
                .bind(mutation.account)
                .fetch_one(&mut **tx)
                .await?;
        if last.is_some_and(|last| last.unix_timestamp() > now.unix_timestamp()) {
            return Err(Error::Unavailable);
        }
        let existing = current(tx, mutation.account).await?;
        if existing
            .as_ref()
            .is_some_and(|value| value.from > now.unix_timestamp())
        {
            return Err(Error::Unavailable);
        }
        let next = transition(existing.as_ref(), mutation.change, now.unix_timestamp())?;
        // The sum of deltas is the current interval's duration. Expired or revoked
        // time is cancelled when restarting; revocation removes the remainder.
        let previous_duration = existing.as_ref().map_or(0, |e| e.until - e.from);
        let delta = next.until - next.from - previous_duration;
        sqlx::query("INSERT INTO premium_ledger(request_id, account_id, actor_id, event_type, duration_days, reason_sha256, entitlement_id, lifecycle_revision, delta_seconds, effective_from, effective_until) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)")
            .bind(mutation.request).bind(mutation.account).bind(actor).bind(kind).bind(days).bind(hash)
            .bind(next.id).bind(next.revision).bind(delta).bind(timestamp(next.from)?).bind(timestamp(next.until)?)
            .execute(&mut **tx).await?;
        sqlx::query("INSERT INTO premium_audit(request_id,actor_id,account_id,event_name) VALUES ($1,$2,$3,$4)")
            .bind(mutation.request).bind(actor).bind(mutation.account)
            .bind(if kind == "GRANT" { "products.premium_granted" } else { "products.premium_revoked" })
            .execute(&mut **tx).await?;
        Ok(next)
    }
    /// Unknown ids are resolved before inserting an authority row. Issuance and
    /// mutations share the same lock, including NONE snapshots.
    pub async fn snapshot(
        &self,
        account: Uuid,
        nonce: &str,
        revision: &str,
    ) -> Result<Vec<u8>, Error> {
        if !self.enabled {
            return Err(Error::Disabled);
        }
        oteryn_db::transaction::run_transaction(&self.pool, async |tx| {
            let tx = tx.connection().await?;
            let authority = self.lock(&mut *tx, account).await?;
            if authority == MAX_REVISION {
                return Err(Error::Unavailable);
            }
            let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
                .fetch_one(&mut *tx)
                .await?;
            let issued = now.unix_timestamp();
            let last: Option<OffsetDateTime> =
                sqlx::query_scalar("SELECT last_issued_at FROM premium_authority WHERE account_id=$1")
                    .bind(account)
                    .fetch_one(&mut *tx)
                    .await?;
            if last.is_some_and(|last| last.unix_timestamp() > issued) {
                return Err(Error::Unavailable);
            }
            let entitlement = current(&mut *tx, account).await?;
            let bytes = super::wire::snapshot(
                entitlement.as_ref(),
                issued,
                authority + 1,
                account,
                nonce,
                revision,
            )?;
            sqlx::query("UPDATE premium_authority SET authority_revision=$2,last_issued_at=$3,updated_at=clock_timestamp() WHERE account_id=$1")
                .bind(account).bind(authority+1).bind(timestamp(issued)?).execute(&mut *tx).await?;
            Ok(bytes)
        })
        .await
    }
}
fn pass_request(account: Uuid, season: Uuid, reward: Uuid, track: &str) -> Uuid {
    let mut digest = Sha256::new();
    digest.update(b"season-pass:premium:v1");
    for id in [account, season, reward] {
        digest.update(id.as_bytes());
    }
    digest.update(track.as_bytes());
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest.finalize()[..16]);
    uuid::Builder::from_custom_bytes(bytes).into_uuid()
}
fn timestamp(value: i64) -> Result<OffsetDateTime, Error> {
    OffsetDateTime::from_unix_timestamp(value).map_err(|_| Error::Unavailable)
}
pub(crate) fn recorded(row: &sqlx::postgres::PgRow) -> Result<Entitlement, Error> {
    let result = Entitlement {
        id: row.try_get("entitlement_id")?,
        revoked: row.try_get::<String, _>("event_type")? == "REVOKE",
        revision: row.try_get("lifecycle_revision")?,
        from: row
            .try_get::<OffsetDateTime, _>("effective_from")?
            .unix_timestamp(),
        until: row
            .try_get::<OffsetDateTime, _>("effective_until")?
            .unix_timestamp(),
    };
    result.validate()?;
    Ok(result)
}
pub(crate) async fn current(
    connection: &mut PgConnection,
    account: Uuid,
) -> Result<Option<Entitlement>, Error> {
    let row = sqlx::query(
        "SELECT * FROM premium_ledger WHERE account_id=$1 ORDER BY lifecycle_revision DESC LIMIT 1",
    )
    .bind(account)
    .fetch_optional(&mut *connection)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let mut result = recorded(&row)?;
    let (sum, count, identities): (i64, i64, i64) = sqlx::query_as(
        "SELECT COALESCE(SUM(delta_seconds),0)::bigint, COUNT(*), COUNT(DISTINCT entitlement_id) FROM premium_ledger WHERE account_id=$1",
    )
    .bind(account)
    .fetch_one(&mut *connection)
    .await?;
    let until = result.from.checked_add(sum).ok_or(Error::Unavailable)?;
    if result.until != until || count != result.revision || identities != 1 {
        return Err(Error::Unavailable);
    }
    result.until = until;
    Ok(Some(result))
}
