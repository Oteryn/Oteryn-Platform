//! Default-off tell-a-friend campaigns. Store callbacks own paid evidence.
use super::{Error, Flags, Kind, Policy, Stage, valid};
use oteryn_db::retry::TransactionError;
use oteryn_web::session::BrowserSession;
use sqlx::{Acquire, PgConnection, PgPool, Row};
use std::{sync::Arc, time::Duration};
use time::OffsetDateTime;
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

mod operations;
#[cfg(test)]
mod tests;
#[path = "web.rs"]
pub mod web;

#[derive(Debug, Clone, Copy)]
pub struct DatabasePolicy;
impl Policy for DatabasePolicy {
    async fn allowed(
        &self,
        conn: &mut PgConnection,
        actor: Uuid,
        other: Uuid,
        kind: Kind,
        stage: Stage,
    ) -> Result<bool, sqlx::Error> {
        // Campaign purchase rewards have their own authoritative evidence. This
        // adapter has no qualification source for the legacy coin claim service.
        if matches!(stage, Stage::Claim) {
            return Ok(false);
        }
        // Eligibility is a locking SQL function. Its evaluation order inside
        // an aggregate/WHERE clause depends on the plan, not the input array.
        // Prepare the complete account set before evaluating either account.
        oteryn_db::mutation_budget(conn).await?;
        sqlx::query("SELECT id FROM accounts WHERE id=ANY($1) ORDER BY id FOR SHARE")
            .bind(vec![actor, other])
            .execute(&mut *conn)
            .await?;
        let active = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM accounts WHERE id=ANY($1) AND account_value_eligible(id)",
        )
        .bind(if actor == other {
            vec![actor]
        } else {
            vec![actor, other]
        })
        .fetch_one(&mut *conn)
        .await?;
        if active != if actor == other { 1 } else { 2 } {
            return Ok(false);
        }
        if matches!(stage, Stage::Statistics) {
            return Ok(true);
        }
        if actor == other {
            return Ok(false);
        }
        if matches!(stage, Stage::Invite) && kind == Kind::Returning {
            let covered: bool = sqlx::query_scalar(
                "SELECT referral_deployment_enabled() AND
                        COALESCE(covered_since<=clock_timestamp()-interval '12 months',false)
                 FROM portal_referral_coverage WHERE id FOR SHARE",
            )
            .fetch_one(&mut *conn)
            .await?;
            if !covered {
                return Ok(false);
            }
            return Ok(sqlx::query_scalar("SELECT last_activity<=clock_timestamp()-interval '12 months' AND created_at<=clock_timestamp()-interval '12 months' FROM referral_activity WHERE account_id=$1 FOR UPDATE")
                .bind(other).fetch_optional(&mut *conn).await? == Some(true));
        }
        Ok(true)
    }
}
impl oteryn_store::premium::Accounts for DatabasePolicy {
    fn state<'a>(
        &'a self,
        account: Uuid,
        conn: &'a mut PgConnection,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        oteryn_store::premium::AccountState,
                        oteryn_store::premium::Error,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let active = oteryn_wallet::value_eligible_in(conn, account).await?;
            Ok(if active {
                oteryn_store::premium::AccountState::Known
            } else {
                oteryn_store::premium::AccountState::Unknown
            })
        })
    }
}
#[derive(Debug, Clone)]
pub struct Campaign<P = DatabasePolicy> {
    pub pool: PgPool,
    pub flags: Flags,
    pub policy: P,
    pub origin: String,
}
impl<P: Policy> Campaign<P> {
    pub fn new(pool: PgPool, flags: Flags, policy: P, origin: String) -> Result<Self, Error> {
        let uri: axum::http::Uri = origin.parse().map_err(|_| Error::Invalid)?;
        if uri.scheme_str() != Some("https")
            || uri.authority().is_none_or(|a| a.as_str().contains('@'))
            || uri.path() != "/"
            || uri.query().is_some()
        {
            return Err(Error::Invalid);
        }
        Ok(Self {
            pool,
            flags,
            policy,
            origin: origin.trim_end_matches('/').into(),
        })
    }
    async fn begin(
        &self,
        accounts: &[Uuid],
    ) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, TransactionError<Error>> {
        if !self.flags.enabled {
            return Err(Error::Disabled.into());
        }
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let enabled: bool =
            sqlx::query_scalar("SELECT enabled FROM referral_campaign_settings WHERE singleton")
                .fetch_one(&mut *tx)
                .await?;
        if !enabled {
            return Err(Error::Disabled.into());
        }
        sqlx::query("SELECT referral_campaign_lock($1)")
            .bind(accounts)
            .execute(&mut *tx)
            .await?;
        Ok(tx)
    }
    async fn actor(
        &self,
        conn: &mut PgConnection,
        actor: Uuid,
    ) -> Result<(), TransactionError<Error>> {
        valid(actor)?;
        if self
            .policy
            .allowed(conn, actor, actor, Kind::New, Stage::Statistics)
            .await?
        {
            Ok(())
        } else {
            Err(Error::Denied.into())
        }
    }
    pub(super) async fn existing_link(&self, actor: Uuid) -> Result<Option<Uuid>, Error> {
        oteryn_db::retry::transaction(|| async {
            let mut tx = self.begin(&[actor]).await?;
            self.actor(&mut tx, actor).await?;
            let code = sqlx::query_scalar("SELECT code FROM referral_links WHERE account_id=$1")
                .bind(actor)
                .fetch_optional(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(code)
        })
        .await
    }
    pub async fn link(&self, actor: Uuid) -> Result<Uuid, Error> {
        self.link_with_session(actor, None).await
    }
    pub(super) async fn link_with_session(
        &self,
        actor: Uuid,
        session: Option<&BrowserSession>,
    ) -> Result<Uuid, Error> {
        oteryn_db::retry::transaction(|| self.link_attempt(actor, session)).await
    }
    async fn link_attempt(
        &self,
        actor: Uuid,
        session: Option<&BrowserSession>,
    ) -> Result<Uuid, TransactionError<Error>> {
        let mut tx = self.begin(&[actor]).await?;
        self.actor(&mut tx, actor).await?;
        let code=sqlx::query_scalar("INSERT INTO referral_links(account_id) VALUES($1) ON CONFLICT(account_id) DO UPDATE SET account_id=EXCLUDED.account_id RETURNING code").bind(actor).fetch_one(&mut *tx).await?;
        live_session(&mut tx, session).await?;
        tx.commit().await?;
        Ok(code)
    }
    /// Charge valid submissions whether or not the recipient qualifies for delivery.
    pub async fn email(&self, actor: Uuid, recipient: &str, kind: Kind) -> Result<(), Error> {
        self.email_with_session(actor, recipient, kind, None).await
    }
    pub(super) async fn email_with_session(
        &self,
        actor: Uuid,
        recipient: &str,
        kind: Kind,
        session: Option<&BrowserSession>,
    ) -> Result<(), Error> {
        oteryn_db::retry::transaction(|| self.email_attempt(actor, recipient, kind, session)).await
    }
    async fn email_attempt(
        &self,
        actor: Uuid,
        recipient: &str,
        kind: Kind,
        session: Option<&BrowserSession>,
    ) -> Result<(), TransactionError<Error>> {
        let recipient = recipient.trim().to_ascii_lowercase();
        let email = regex::Regex::new(
            r"^[a-z0-9.!#$%&'*+/=?^_`{|}~-]+@[a-z0-9](?:[a-z0-9.-]*[a-z0-9])?\.[a-z]{2,63}$",
        )
        .map_err(|_| Error::Unavailable)?;
        if recipient.len() > 254
            || recipient.contains("..")
            || recipient.starts_with('.')
            || recipient.contains(".@")
            || !email.is_match(&recipient)
        {
            return Err(Error::Invalid.into());
        }
        // Returning invitations may bind an existing account under the qualification lock.
        let target = if kind == Kind::Returning {
            sqlx::query_scalar("SELECT id FROM accounts WHERE lower(email)=$1")
                .bind(&recipient)
                .fetch_optional(&self.pool)
                .await?
        } else {
            None
        };
        let mut tx = self.begin(&[actor, target.unwrap_or(actor)]).await?;
        self.actor(&mut tx, actor).await?;
        let (daily, returning, submitted_at): (i64, i64, OffsetDateTime) = sqlx::query_as(
            "SELECT count(*) FILTER (WHERE created_at>statement_timestamp()-interval '24 hours'),
                    count(*) FILTER (WHERE kind='returning'), statement_timestamp()
             FROM (
                 SELECT a.created_at,i.kind
                 FROM referral_email_attempts a
                 JOIN referral_email_invitations i ON i.id=a.invitation_id
                 WHERE a.inviter_id=$1 AND a.created_at>statement_timestamp()-interval '30 days'
                 UNION ALL
                 SELECT created_at,kind FROM referral_email_refusals
                 WHERE inviter_id=$1 AND created_at>statement_timestamp()-interval '30 days'
             ) submissions",
        )
        .bind(actor)
        .fetch_one(&mut *tx)
        .await?;
        if daily >= 25 || (kind == Kind::Returning && returning >= 20) {
            return Err(Error::Denied.into());
        }
        let result = self
            .queue_email(&mut tx, actor, &recipient, kind, target, submitted_at)
            .await;
        let outcome = match result {
            Ok(()) => Ok(()),
            Err(TransactionError::Application(Error::Denied)) => {
                // Deliverable submissions already have an attempt. Retain only the
                // actor, kind and time for the others; no recipient data is needed.
                sqlx::query("INSERT INTO referral_email_refusals(inviter_id,kind,created_at) VALUES ($1,$2,$3)")
                    .bind(actor)
                    .bind(kind.name())
                    .bind(submitted_at)
                    .execute(&mut *tx)
                    .await?;
                Err(Error::Denied.into())
            }
            Err(error) => return Err(error),
        };
        live_session(&mut tx, session).await?;
        tx.commit().await?;
        outcome
    }
    async fn queue_email(
        &self,
        conn: &mut PgConnection,
        actor: Uuid,
        recipient: &str,
        kind: Kind,
        target: Option<Uuid>,
        submitted_at: OffsetDateTime,
    ) -> Result<(), TransactionError<Error>> {
        let own: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM accounts WHERE id=$1 AND lower(email)=$2)",
        )
        .bind(actor)
        .bind(recipient)
        .fetch_one(&mut *conn)
        .await?;
        if own {
            return Err(Error::Denied.into());
        }
        let old: Option<(Uuid, bool, Option<Uuid>)> = sqlx::query_as(
            "SELECT id,created_at<=clock_timestamp()-interval '14 days',recipient_account_id
             FROM referral_email_invitations WHERE inviter_id=$1 AND recipient=$2 AND kind=$3",
        )
        .bind(actor)
        .bind(recipient)
        .bind(kind.name())
        .fetch_optional(&mut *conn)
        .await?;
        if old.is_some_and(|(_, allowed, _)| !allowed) {
            return Err(Error::Denied.into());
        }
        if kind == Kind::Returning {
            let target = target.ok_or(Error::Denied)?;
            let matches: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM accounts WHERE id=$1 AND lower(email)=$2)",
            )
            .bind(target)
            .bind(recipient)
            .fetch_one(&mut *conn)
            .await?;
            if !matches {
                return Err(Error::Denied.into());
            }
            // Replays keep the original recipient and eligibility snapshot.
            if let Some((id, _, original)) = old {
                if original != Some(target) {
                    // Older rows can only be linked by the original binding.
                    let legacy_matches: bool = sqlx::query_scalar(
                        "UPDATE referral_email_invitations i SET recipient_account_id=$2
                         FROM referral_campaign_invitations c
                         WHERE i.id=$1 AND i.recipient_account_id IS NULL
                           AND c.invitee_id=$2 AND c.inviter_id=i.inviter_id
                           AND c.kind=i.kind AND c.created_at=i.created_at
                         RETURNING true",
                    )
                    .bind(id)
                    .bind(target)
                    .fetch_optional(&mut *conn)
                    .await?
                    .unwrap_or(false);
                    if !legacy_matches {
                        return Err(Error::Denied.into());
                    }
                }
            } else {
                self.bind(conn, actor, target, kind).await?;
            }
        } else {
            if old.is_some_and(|(_, _, original)| original.is_some()) {
                return Err(Error::Denied.into());
            }
            let registered: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM accounts WHERE lower(email)=$1)")
                    .bind(recipient)
                    .fetch_one(&mut *conn)
                    .await?;
            if registered {
                return Err(Error::Denied.into());
            }
        }
        let id = if let Some((id, _, _)) = old {
            id
        } else {
            sqlx::query_scalar("INSERT INTO referral_email_invitations(inviter_id,recipient,kind,recipient_account_id) VALUES($1,$2,$3,$4) RETURNING id")
                .bind(actor).bind(recipient).bind(kind.name()).bind(target).fetch_one(&mut *conn).await?
        };
        sqlx::query(
            "INSERT INTO referral_email_attempts(invitation_id,inviter_id,created_at,updated_at)
             VALUES($1,$2,$3,$3)",
        )
        .bind(id)
        .bind(actor)
        .bind(submitted_at)
        .execute(&mut *conn)
        .await?;
        Ok(())
    }
    async fn invitation_kind(&self, code: Uuid) -> Result<Kind, Error> {
        oteryn_db::retry::transaction(|| self.invitation_kind_attempt(code)).await
    }
    async fn invitation_kind_attempt(&self, code: Uuid) -> Result<Kind, TransactionError<Error>> {
        valid(code)?;
        if !self.flags.enabled {
            return Err(Error::Disabled.into());
        }
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let (enabled, name): (bool, Option<String>) = sqlx::query_as(
            "SELECT enabled, CASE WHEN enabled THEN (
                 SELECT 'new' FROM referral_links WHERE code=$1
                 UNION ALL
                 SELECT kind FROM referral_email_invitations
                 WHERE id=$1 AND referral_email_code_open(id,created_at)
             ) END
             FROM referral_campaign_settings WHERE singleton",
        )
        .bind(code)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        if !enabled {
            return Err(Error::Disabled.into());
        }
        match name.as_deref() {
            Some("new") => Ok(Kind::New),
            Some("returning") => Ok(Kind::Returning),
            _ => Err(Error::Denied.into()),
        }
    }
    pub async fn accept(&self, actor: Uuid, code: Uuid) -> Result<(), Error> {
        self.accept_with_session(actor, code, None).await
    }
    pub(super) async fn accept_with_session(
        &self,
        actor: Uuid,
        code: Uuid,
        session: Option<&BrowserSession>,
    ) -> Result<(), Error> {
        oteryn_db::retry::transaction(|| self.accept_attempt(actor, code, session)).await
    }
    async fn accept_attempt(
        &self,
        actor: Uuid,
        code: Uuid,
        session: Option<&BrowserSession>,
    ) -> Result<(), TransactionError<Error>> {
        valid(code)?;
        if !self.flags.enabled {
            return Err(Error::Disabled.into());
        }
        // Discover immutable invitation ownership before taking 5600; reread
        // the invitation and all eligibility evidence inside the transaction.
        let inviter: Option<Uuid> = sqlx::query_scalar("SELECT account_id FROM referral_links WHERE code=$1 UNION ALL SELECT inviter_id FROM referral_email_invitations WHERE id=$1")
            .bind(code).fetch_optional(&self.pool).await?;
        let mut tx = self.begin(&[actor, inviter.unwrap_or(actor)]).await?;
        self.actor(&mut tx, actor).await?;
        let owner: Option<(Uuid, OffsetDateTime, Option<String>, String)> = sqlx::query_as(
            "SELECT account_id,created_at,NULL::text,'new' FROM referral_links WHERE code=$1
             UNION ALL
             SELECT inviter_id,created_at,recipient,kind FROM referral_email_invitations
             WHERE id=$1 AND referral_email_code_open(id,created_at)
               AND (recipient_account_id IS NULL OR recipient_account_id=$2)",
        )
        .bind(code)
        .bind(actor)
        .fetch_optional(&mut *tx)
        .await?;
        let (owner, created, recipient, kind) = owner.ok_or(Error::Denied)?;
        if Some(owner) != inviter {
            return Err(Error::Denied.into());
        }
        if kind == "returning" {
            let bound: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM referral_campaign_invitations i JOIN accounts a ON a.id=i.invitee_id WHERE i.inviter_id=$1 AND i.invitee_id=$2 AND i.kind='returning' AND lower(a.email)=$3)")
                .bind(owner).bind(actor).bind(recipient).fetch_one(&mut *tx).await?;
            return if bound {
                Ok(())
            } else {
                Err(Error::Denied.into())
            };
        }
        let eligible: bool=sqlx::query_scalar("SELECT created_at>=$2 AND created_at>clock_timestamp()-interval '7 days' AND ($3::text IS NULL OR lower(email)=$3) AND NOT EXISTS(SELECT 1 FROM store_orders WHERE account_id=$1) FROM accounts WHERE id=$1")
            .bind(actor).bind(created).bind(recipient.as_deref()).fetch_one(&mut *tx).await?;
        if !eligible {
            return Err(Error::Denied.into());
        }
        self.bind(&mut tx, owner, actor, Kind::New).await?;
        if recipient.is_some() {
            sqlx::query(
                "UPDATE referral_email_invitations SET recipient_account_id=$2
                 WHERE id=$1 AND recipient_account_id IS NULL",
            )
            .bind(code)
            .bind(actor)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query("SELECT referral_campaign_reward('starter:'||i.id,invitee_id,'starter',3,NULL,a.created_at+interval '7 days') FROM referral_campaign_invitations i JOIN accounts a ON a.id=i.invitee_id WHERE i.invitee_id=$1")
            .bind(actor).execute(&mut *tx).await?;
        live_session(&mut tx, session).await?;
        tx.commit().await?;
        Ok(())
    }
    async fn bind(
        &self,
        conn: &mut PgConnection,
        inviter: Uuid,
        invitee: Uuid,
        kind: Kind,
    ) -> Result<(), TransactionError<Error>> {
        if inviter == invitee
            || !self
                .policy
                .allowed(conn, inviter, invitee, kind, Stage::Invite)
                .await?
        {
            return Err(Error::Denied.into());
        }
        let existing: Option<(Uuid, String)> = sqlx::query_as(
            "SELECT inviter_id,kind FROM referral_campaign_invitations WHERE invitee_id=$1",
        )
        .bind(invitee)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some((owner, name)) = existing {
            return if owner == inviter && name == kind.name() {
                Ok(())
            } else {
                Err(Error::Denied.into())
            };
        }
        let cycle = super::ancestry_denied(conn, inviter, invitee, true).await?
            || sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM referral_invitations WHERE invitee_id=$1)",
            )
            .bind(invitee)
            .fetch_one(&mut *conn)
            .await?;
        if cycle {
            return Err(Error::Denied.into());
        }
        sqlx::query("INSERT INTO referral_campaign_invitations(inviter_id,invitee_id,kind) VALUES($1,$2,$3)").bind(inviter).bind(invitee).bind(kind.name()).execute(conn).await?;
        Ok(())
    }
}

async fn live_session(
    conn: &mut PgConnection,
    session: Option<&BrowserSession>,
) -> Result<(), TransactionError<Error>> {
    if let Some(session) = session
        && !session.live_in(conn).await?
    {
        return Err(Error::Conflict.into());
    }
    Ok(())
}

/// Periodic reconciliation uses the same premium ledger as other store grants.
#[derive(Debug)]
pub struct Worker {
    premium_enabled: bool,
    pub campaign: Campaign,
    pub sender: Option<Arc<dyn oteryn_notify::EmailSender>>,
}
impl Worker {
    pub fn configured(pool: PgPool) -> Result<Self, Box<dyn std::error::Error>> {
        let enabled = std::env::var("PORTAL_REFERRALS_ENABLED").as_deref() == Ok("true");
        let origin = if enabled {
            std::env::var("OTERYN_PUBLIC_ORIGIN")?
        } else {
            "https://localhost".into()
        };
        let sender = if enabled {
            match std::env::var("OTERYN_SMTP_HOST") {
                Ok(host) => Some(Arc::new(
                    oteryn_notify::SmtpSender::new(
                        &host,
                        std::env::var("OTERYN_SMTP_USERNAME")?,
                        std::env::var("OTERYN_SMTP_PASSWORD")?,
                        std::env::var("OTERYN_MAIL_FROM")?,
                    )
                    .map_err(|_| "referral mail configuration invalid")?,
                ) as Arc<dyn oteryn_notify::EmailSender>),
                Err(_) => None,
            }
        } else {
            None
        };
        Ok(Self {
            premium_enabled: std::env::var("OTERYN_PREMIUM_ENABLED").as_deref() == Ok("true"),
            campaign: Campaign::new(pool, Flags { enabled }, DatabasePolicy, origin)?,
            sender,
        })
    }
    pub async fn process(&self) -> Result<(), Error> {
        if !self.campaign.flags.enabled {
            return Ok(());
        }
        // The outbox allows 30 seconds for execution and acknowledgement.
        let deadline = Instant::now() + Duration::from_secs(25);
        let enabled: bool = timeout_at(
            deadline,
            sqlx::query_scalar("SELECT enabled FROM referral_campaign_settings WHERE singleton")
                .fetch_one(&self.campaign.pool),
        )
        .await
        .map_err(|_| Error::Unavailable)??;
        if !enabled {
            return Ok(());
        }
        timeout_at(
            deadline,
            sqlx::query(
                "DELETE FROM referral_email_refusals WHERE id IN (
                     SELECT id FROM referral_email_refusals
                     WHERE created_at<=statement_timestamp()-interval '30 days'
                     ORDER BY created_at LIMIT 1000 FOR UPDATE SKIP LOCKED
                 )",
            )
            .execute(&self.campaign.pool),
        )
        .await
        .map_err(|_| Error::Unavailable)??;
        let premium_failed = timeout_at(deadline, self.process_rewards())
            .await
            .map_err(|_| Error::Unavailable)??;
        if let Some(sender) = &self.sender {
            let last_send = deadline - Duration::from_secs(3);
            for _ in 0..25 {
                if Instant::now() >= last_send
                    || !timeout_at(deadline, self.deliver_one(sender.as_ref(), last_send))
                        .await
                        .map_err(|_| Error::Unavailable)??
                {
                    break;
                }
            }
        }
        if premium_failed {
            return Err(Error::Unavailable);
        }
        Ok(())
    }

    async fn process_rewards(&self) -> Result<bool, Error> {
        let candidates: Vec<(Uuid,String)>=sqlx::query_as("SELECT DISTINCT s.account_id,s.data->>'referral.code' FROM web_sessions s JOIN accounts a ON a.id=s.account_id WHERE s.data ? 'referral.code' AND account_value_eligible(a.id) ORDER BY s.account_id,s.data->>'referral.code' LIMIT 100").fetch_all(&self.campaign.pool).await?;
        for (account, code) in candidates {
            if let Ok(code) = Uuid::parse_str(&code) {
                match self.campaign.accept(account, code).await {
                    Ok(()) | Err(Error::Denied | Error::Invalid) => {}
                    Err(error) => return Err(error),
                }
            }
            // Success, permanent refusal and malformed evidence are terminal.
            // A transient failure above leaves the evidence available for retry.
            sqlx::query("UPDATE web_sessions SET data=data-'referral.code',updated_at=clock_timestamp() WHERE account_id=$1 AND data->>'referral.code'=$2")
                .bind(account).bind(&code).execute(&self.campaign.pool).await?;
        }
        let ledger = oteryn_store::premium::repository::Ledger::new(
            self.campaign.pool.clone(),
            Arc::new(DatabasePolicy),
            self.premium_enabled,
        );
        let ids: Vec<Uuid>=sqlx::query_scalar("SELECT r.id FROM referral_campaign_rewards r JOIN accounts a ON a.id=r.account_id WHERE $1 AND r.kind='premium' AND r.applied_at IS NULL AND coalesce(r.next_attempt_at,r.created_at)<=statement_timestamp() AND account_value_eligible(a.id) ORDER BY coalesce(r.next_attempt_at,r.created_at),r.created_at,r.id LIMIT 100").bind(self.premium_enabled).fetch_all(&self.campaign.pool).await?;
        let mut premium_failed = false;
        for id in ids {
            let mut tx = self.campaign.pool.begin().await?;
            oteryn_db::mutation_budget(&mut tx).await?;
            let locked: Option<Uuid>=sqlx::query_scalar("SELECT id FROM referral_campaign_rewards WHERE id=$1 AND applied_at IS NULL AND coalesce(next_attempt_at,created_at)<=statement_timestamp() FOR UPDATE SKIP LOCKED")
                .bind(id).fetch_optional(&mut *tx).await?;
            if locked.is_none() {
                continue;
            }
            let mut grant = tx.begin().await?;
            oteryn_db::mutation_budget(&mut grant).await?;
            if ledger.grant_referral_in(&mut grant, id).await.is_err() {
                grant.rollback().await?;
                sqlx::query("UPDATE referral_campaign_rewards SET next_attempt_at=clock_timestamp()+interval '5 minutes',updated_at=clock_timestamp() WHERE id=$1")
                    .bind(id).execute(&mut *tx).await?;
                premium_failed = true;
            } else {
                grant.commit().await?;
                sqlx::query("UPDATE referral_campaign_rewards SET applied_at=clock_timestamp(),updated_at=clock_timestamp() WHERE id=$1")
                    .bind(id).execute(&mut *tx).await?;
            }
            tx.commit().await?;
        }
        Ok(premium_failed)
    }

    async fn deliver_one(
        &self,
        sender: &dyn oteryn_notify::EmailSender,
        last_send: Instant,
    ) -> Result<bool, Error> {
        let mut tx = self.campaign.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        // Serialize delivery budgets across workers without holding the
        // referral qualification lock (5600) during SMTP I/O.
        sqlx::query("SELECT pg_advisory_xact_lock(5601)")
            .execute(&mut *tx)
            .await?;
        let row=sqlx::query("SELECT a.id,i.id AS code,i.recipient,owner.locale FROM referral_email_attempts a JOIN referral_email_invitations i ON i.id=a.invitation_id JOIN accounts owner ON owner.id=i.inviter_id WHERE a.delivered_at IS NULL AND a.next_attempt_at<=clock_timestamp() AND community_invitation_delivery_eligible(owner.id) AND (SELECT count(*) FROM referral_email_attempts sent WHERE sent.inviter_id=a.inviter_id AND sent.delivered_at>clock_timestamp()-interval '24 hours')<25 AND (i.kind<>'returning' OR (SELECT count(*) FROM referral_email_attempts sent JOIN referral_email_invitations invitation ON invitation.id=sent.invitation_id WHERE sent.inviter_id=a.inviter_id AND invitation.kind='returning' AND sent.delivered_at>clock_timestamp()-interval '30 days')<20) ORDER BY a.created_at,a.id FOR UPDATE OF a SKIP LOCKED LIMIT 1")
            .fetch_optional(&mut *tx).await?;
        let Some(row) = row else {
            return Ok(false);
        };
        if Instant::now() >= last_send {
            return Ok(false);
        }
        let id: Uuid = row.try_get("id")?;
        let lang: String = row.try_get("locale")?;
        let url = format!(
            "{}/{lang}/referrals/{}",
            self.campaign.origin,
            row.try_get::<Uuid, _>("code")?
        );
        let subject = web::translate(&lang, "mail-title")?;
        let body = format!("{}\n\n{url}", web::translate(&lang, "mail-body")?);
        let email = oteryn_notify::Email {
            id,
            recipient: row.try_get("recipient")?,
            subject,
            text: body.clone(),
            html: format!("<p>{}</p><p>{url}</p>", web::translate(&lang, "mail-body")?),
            unsubscribe: None,
        };
        let send_deadline = last_send.min(Instant::now() + Duration::from_secs(5));
        let sent = timeout_at(send_deadline, sender.send(&email)).await;
        if !matches!(sent, Ok(Ok(()))) {
            sqlx::query("UPDATE referral_email_attempts SET delivery_attempts=delivery_attempts+1,next_attempt_at=clock_timestamp()+make_interval(secs=>LEAST(3600,30*power(2,LEAST(delivery_attempts,7)))::double precision),updated_at=clock_timestamp() WHERE id=$1").bind(id).execute(&mut *tx).await?;
        } else {
            sqlx::query("UPDATE referral_email_attempts SET delivered_at=clock_timestamp(),updated_at=clock_timestamp() WHERE id=$1").bind(id).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(true)
    }
}
impl oteryn_db::outbox::Cleanup for Worker {
    fn clean(&self) -> oteryn_db::outbox::CleanupFuture<'_> {
        Box::pin(async { self.process().await.map_err(|e| e.to_string()) })
    }
}
