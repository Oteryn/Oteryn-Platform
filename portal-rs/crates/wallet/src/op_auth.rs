//! One-use, transaction-bound authorizations for outgoing coin operations.
use crate::{Error, Refusal, ledger};
use sqlx::{PgConnection, Postgres, Transaction};
use uuid::Uuid;

pub fn enabled() -> bool {
    std::env::var("OTERYN_COIN_OP_AUTH_ENABLED").as_deref() == Ok("true")
}

#[derive(Clone, Copy, Debug)]
pub enum Effect {
    BrowserTransfer,
    BazaarBid,
    BazaarPayment,
    StoreGrant,
}

impl Effect {
    fn code(self) -> &'static str {
        match self {
            Self::BrowserTransfer => "browser_transfer",
            Self::BazaarBid => "bazaar_bid",
            Self::BazaarPayment => "bazaar_payment",
            Self::StoreGrant => "store_grant",
        }
    }
}

#[derive(Debug)]
pub struct Binding<'a> {
    pub operation: Uuid,
    pub effect: Effect,
    pub sender: Uuid,
    pub recipient: Uuid,
    pub amount: i64,
    /// Canonical sale or grant details, in addition to the account binding.
    pub context: &'a str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Challenge {
    Ready,
    Email,
    Totp,
}

impl Challenge {
    fn factor(self) -> &'static str {
        match self {
            Self::Ready => "none",
            Self::Email => "email",
            Self::Totp => "totp",
        }
    }
}

impl Binding<'_> {
    pub(crate) async fn needs_step_up(&self, db: &mut PgConnection) -> Result<bool, Error> {
        self.needs_step_up_with_native(db, false).await
    }

    pub(crate) async fn needs_step_up_with_native(
        &self,
        db: &mut PgConnection,
        native: bool,
    ) -> Result<bool, Error> {
        let threshold = match std::env::var("OTERYN_COIN_OP_AUTH_THRESHOLD") {
            Ok(value) => value
                .parse::<u64>()
                .map_err(|_| Refusal::TransferStateUnknown)?,
            Err(std::env::VarError::NotPresent) => 100,
            Err(_) => return Err(Refusal::TransferStateUnknown.into()),
        };
        let amount = u64::try_from(self.amount).map_err(|_| Refusal::InvalidAmount)?;
        if self.amount <= 0 {
            return Err(Refusal::InvalidAmount.into());
        }
        if amount > threshold {
            return Ok(true);
        }
        if self.sender == self.recipient {
            return Ok(false);
        }
        let known: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM wallet_op_authorizations p JOIN wallet_transfers t
               ON t.id=p.operation_id AND t.sender_id=p.sender_id AND t.recipient_id=p.recipient_id
               WHERE p.effect='browser_transfer' AND p.consumed_at IS NOT NULL
                 AND p.sender_id=$1 AND p.recipient_id=$2)",
        )
        .bind(self.sender)
        .bind(self.recipient)
        .fetch_one(&mut *db)
        .await?;
        if known || !native {
            return Ok(!known);
        }
        let known: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM wallet_coin_wire_operations w
               JOIN wallet_transfers t ON t.id=w.operation_id
               WHERE w.version=2 AND w.route='transfers'
                 AND t.sender_id=$1 AND t.recipient_id=$2)",
        )
        .bind(self.sender)
        .bind(self.recipient)
        .fetch_one(db)
        .await?;
        Ok(!known)
    }
}

/// Prepare or revisit the same operation. The caller supplies the session
/// from trusted middleware. Retrying an unexpired challenge sends no new mail.
pub async fn prepare_in(
    tx: &mut Transaction<'_, Postgres>,
    binding: &Binding<'_>,
    session: &[u8],
) -> Result<Challenge, Error> {
    if !crate::value_eligible_in(tx, binding.sender).await? {
        return Err(Refusal::AccountDenied.into());
    }
    let (generation, mfa): (i64, bool) = sqlx::query_as(
        "SELECT a.native_security_generation,
             EXISTS (SELECT FROM account_mfa_totp WHERE account_id=a.id AND confirmed)
         FROM accounts a JOIN web_sessions s ON s.account_id=a.id
         WHERE a.id=$1 AND a.email_verified_at IS NOT NULL AND s.id_hash=$2
           AND s.idle_expires_at>clock_timestamp() AND s.absolute_expires_at>clock_timestamp()
         FOR SHARE OF s",
    )
    .bind(binding.sender)
    .bind(session)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Refusal::AccountDenied)?;
    let committed: Option<bool> = sqlx::query_scalar(
        "SELECT (effect,sender_id,recipient_id,amount,context)=($2,$3,$4,$5,$6)
         FROM wallet_op_authorizations WHERE operation_id=$1 AND consumed_at IS NOT NULL",
    )
    .bind(binding.operation)
    .bind(binding.effect.code())
    .bind(binding.sender)
    .bind(binding.recipient)
    .bind(binding.amount)
    .bind(binding.context)
    .fetch_optional(&mut **tx)
    .await?;
    if let Some(exact) = committed {
        return if exact {
            Ok(Challenge::Ready)
        } else {
            Err(Refusal::IdempotencyConflict.into())
        };
    }
    ledger::lock(tx, binding.sender).await?;
    if matches!(binding.effect, Effect::BrowserTransfer) {
        crate::outgoing::check_browser_transfer(
            tx,
            binding.sender,
            binding.amount,
            crate::coin_maturity_enabled(),
        )
        .await?;
    } else {
        crate::outgoing::check(tx, binding.sender).await?;
    }
    let challenge = if !binding.needs_step_up(tx).await? {
        Challenge::Ready
    } else if mfa {
        Challenge::Totp
    } else {
        Challenge::Email
    };
    let token: Option<Uuid> = if challenge == Challenge::Email {
        Some(
            sqlx::query_scalar("SELECT gen_random_uuid()")
                .fetch_one(&mut **tx)
                .await?,
        )
    } else {
        None
    };
    let changed = sqlx::query(
        "INSERT INTO wallet_op_authorizations AS p (operation_id,effect,sender_id,recipient_id,
            amount,context,session_hash,security_generation,factor,email_digest,expires_at,verified_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,sha256(convert_to($10::uuid::text,'UTF8')),
                 clock_timestamp()+interval '10 minutes', CASE WHEN $9='none' THEN clock_timestamp() END)
         ON CONFLICT (operation_id) DO UPDATE SET
           security_generation=EXCLUDED.security_generation, factor=EXCLUDED.factor,
           email_digest=EXCLUDED.email_digest, expires_at=EXCLUDED.expires_at,
           verified_at=EXCLUDED.verified_at
         WHERE (p.effect,p.sender_id,p.recipient_id,p.amount,p.context,p.session_hash)
               = ($2,$3,$4,$5,$6,$7) AND p.consumed_at IS NULL
           AND (p.expires_at<=clock_timestamp() OR p.security_generation<>$8 OR p.factor<>$9)",
    )
    .bind(binding.operation)
    .bind(binding.effect.code())
    .bind(binding.sender)
    .bind(binding.recipient)
    .bind(binding.amount)
    .bind(binding.context)
    .bind(session)
    .bind(generation)
    .bind(challenge.factor())
    .bind(token)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    let approved: Option<bool> = sqlx::query_scalar(
        "SELECT verified_at IS NOT NULL FROM wallet_op_authorizations
         WHERE operation_id=$1 AND effect=$2 AND sender_id=$3 AND recipient_id=$4
           AND amount=$5 AND context=$6 AND session_hash=$7",
    )
    .bind(binding.operation)
    .bind(binding.effect.code())
    .bind(binding.sender)
    .bind(binding.recipient)
    .bind(binding.amount)
    .bind(binding.context)
    .bind(session)
    .fetch_optional(&mut **tx)
    .await?;
    match approved {
        None => return Err(Refusal::IdempotencyConflict.into()),
        Some(true) => return Ok(Challenge::Ready),
        Some(false) => {}
    }
    if changed == 1
        && let Some(token) = token
    {
        enqueue_confirmation(tx, binding, token).await?;
    }
    Ok(challenge)
}

pub(crate) async fn enqueue_confirmation(
    db: &mut PgConnection,
    binding: &Binding<'_>,
    token: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "WITH message AS (
             SELECT id, email,
                    CASE WHEN coalesce(mail_locale,locale)='pl' THEN 'Potwierdź operację na monetach'
                         ELSE 'Confirm your coin operation' END AS subject,
                    format(E'%s\n%s: %s\n%s: %s\n%s: %s\n%s: %s',
                           CASE WHEN coalesce(mail_locale,locale)='pl' THEN 'Kod jest ważny przez 10 minut.'
                                ELSE 'This code expires in 10 minutes.' END,
                           'Operation', $2::uuid, 'Recipient', $3::uuid, 'Coins', $4::bigint, 'Code', $5::uuid) AS body
             FROM accounts WHERE id=$1
         ), mail AS (
             INSERT INTO email_outbox (account_id,category,recipient,subject,text_body,html_body)
             SELECT id,'security',email,subject,body,'<pre>'||body||'</pre>' FROM message RETURNING id
         )
         INSERT INTO outbox (kind,payload,idempotency_key)
         SELECT 'notify.email',to_jsonb(id),id::text FROM mail",
    )
    .bind(binding.sender)
    .bind(binding.operation)
    .bind(binding.recipient)
    .bind(binding.amount)
    .bind(token)
    .execute(db)
    .await?;
    Ok(())
}

/// Caller must first prepare the same binding in this transaction. The
/// identity adapter must verify a TOTP against the currently enrolled factor
/// in this transaction before passing `totp_verified`.
pub async fn approve_in(
    tx: &mut Transaction<'_, Postgres>,
    binding: &Binding<'_>,
    session: &[u8],
    email_code: Option<Uuid>,
    totp_verified: bool,
) -> Result<bool, Error> {
    let count = sqlx::query(
        "UPDATE wallet_op_authorizations SET verified_at=clock_timestamp(),email_digest=NULL
         WHERE operation_id=$1 AND effect=$2 AND sender_id=$3 AND recipient_id=$4
           AND amount=$5 AND context=$6 AND session_hash=$7 AND consumed_at IS NULL
           AND verified_at IS NULL AND expires_at>clock_timestamp()
           AND ((factor='email' AND email_digest=sha256(convert_to($8::uuid::text,'UTF8')))
                OR (factor='totp' AND $9))",
    )
    .bind(binding.operation)
    .bind(binding.effect.code())
    .bind(binding.sender)
    .bind(binding.recipient)
    .bind(binding.amount)
    .bind(binding.context)
    .bind(session)
    .bind(email_code)
    .bind(totp_verified)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    Ok(count == 1)
}

/// Called for a fresh effect under the sender identity and Wallet locks,
/// after the operation's normal exact-replay check.
pub async fn consume_in(
    db: &mut PgConnection,
    binding: &Binding<'_>,
    session: &[u8],
) -> Result<(), Error> {
    crate::outgoing::check(db, binding.sender).await?;
    let needs_step_up = binding.needs_step_up(db).await?;
    let consumed: bool =
        sqlx::query_scalar("SELECT wallet_consume_op_authorization($1,$2,$3,$4,$5,$6,$7,$8)")
            .bind(binding.operation)
            .bind(binding.effect.code())
            .bind(binding.sender)
            .bind(binding.recipient)
            .bind(binding.amount)
            .bind(binding.context)
            .bind(session)
            .bind(needs_step_up)
            .fetch_one(db)
            .await?;
    if !consumed {
        return Err(Refusal::TransferStateUnknown.into());
    }
    Ok(())
}
/// The v1 Game request carries no operation-scoped session provenance.
pub(crate) async fn legacy_transfer_replay(pool: &sqlx::PgPool, key: Uuid) -> Result<bool, Error> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM wallet_transfers WHERE id=$1) AND NOT EXISTS(
             SELECT FROM wallet_op_authorizations WHERE operation_id=$1
               AND effect='browser_transfer' AND consumed_at IS NOT NULL)",
    )
    .bind(key)
    .fetch_one(pool)
    .await?)
}

pub async fn approved_browser_in(
    pool: &sqlx::PgPool,
    binding: &Binding<'_>,
    session: &[u8],
) -> Result<(), Error> {
    approved_browser_on(&mut *pool.acquire().await?, binding, session).await
}

/// Re-evaluate the rule under the sender Wallet lock and keep the matching
/// proof locked until the transfer trigger consumes it.
pub(crate) async fn approved_browser_on(
    db: &mut PgConnection,
    binding: &Binding<'_>,
    session: &[u8],
) -> Result<(), Error> {
    let needs_step_up = binding.needs_step_up(db).await?;
    let proof: Option<(bool, bool)> = sqlx::query_as(
        "SELECT (effect,sender_id,recipient_id,amount,context)=($2,$3,$4,$5,$6),
                consumed_at IS NOT NULL OR (session_hash=$7 AND verified_at IS NOT NULL
                    AND expires_at>clock_timestamp() AND (NOT $8 OR factor<>'none'))
         FROM wallet_op_authorizations WHERE operation_id=$1 FOR UPDATE",
    )
    .bind(binding.operation)
    .bind(binding.effect.code())
    .bind(binding.sender)
    .bind(binding.recipient)
    .bind(binding.amount)
    .bind(binding.context)
    .bind(session)
    .bind(needs_step_up)
    .fetch_optional(&mut *db)
    .await?;
    match proof {
        Some((false, _)) => Err(Refusal::IdempotencyConflict.into()),
        Some((true, true)) => Ok(()),
        _ => Err(Refusal::TransferStateUnknown.into()),
    }
}

pub(crate) async fn require_no_browser_proof(
    db: &mut PgConnection,
    operation: Uuid,
) -> Result<(), Error> {
    let has_proof: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM wallet_op_authorizations WHERE operation_id=$1)",
    )
    .bind(operation)
    .fetch_one(db)
    .await?;
    if has_proof {
        return Err(Refusal::TransferStateUnknown.into());
    }
    Ok(())
}

pub(crate) async fn require_browser_session(
    db: &mut PgConnection,
    sender: Uuid,
    session: &[u8],
) -> Result<(), Error> {
    let authorized: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM web_sessions WHERE id_hash=$1 AND account_id=$2
           AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()
           FOR SHARE)",
    )
    .bind(session)
    .bind(sender)
    .fetch_one(db)
    .await?;
    if !authorized {
        return Err(Refusal::AccountDenied.into());
    }
    Ok(())
}

/// Carry the authenticated browser session and the canonical request digest into
/// the Wallet debit. These settings belong to the Store purchase transaction.
pub async fn bind_store_grant_in(
    tx: &mut Transaction<'_, Postgres>,
    context: &str,
    session: &[u8],
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "SELECT set_config('oteryn.store_checkout_digest', $1, true),
                set_config('oteryn.store_checkout_session', encode($2,'hex'), true)",
    )
    .bind(context)
    .bind(session)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// The Store supplies the amount from its locked, authoritative grant quote.
/// At commit the constraint checks the request digest against the stored order.
pub(crate) async fn consume_store_grant_in(
    db: &mut PgConnection,
    operation: Uuid,
    account: Uuid,
    amount: i64,
) -> Result<(), Error> {
    let (context, session): (Option<String>, Option<Vec<u8>>) = sqlx::query_as(
        "SELECT nullif(current_setting('oteryn.store_checkout_digest', true), ''),
                decode(nullif(current_setting('oteryn.store_checkout_session', true), ''), 'hex')",
    )
    .fetch_one(&mut *db)
    .await?;
    let (Some(context), Some(session)) = (context, session) else {
        return Err(Refusal::TransferStateUnknown.into());
    };
    consume_in(
        db,
        &Binding {
            operation,
            effect: Effect::StoreGrant,
            sender: account,
            recipient: account,
            amount,
            context: &context,
        },
        &session,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Ledger, WalletFlags, wire::DatabasePolicy};
    use sqlx::{AssertSqlSafe, Connection, PgPool, postgres::PgConnectOptions};

    async fn email_code(
        pool: &PgPool,
        binding: &Binding<'_>,
    ) -> Result<Uuid, Box<dyn std::error::Error>> {
        let code: String = sqlx::query_scalar(
            "SELECT split_part(text_body,'Code: ',2) FROM email_outbox
             WHERE account_id=$1 AND text_body LIKE '%'||$2::uuid::text||'%'
               AND subject='Confirm your coin operation'",
        )
        .bind(binding.sender)
        .bind(binding.operation)
        .fetch_one(pool)
        .await?;
        Ok(code.parse()?)
    }

    #[tokio::test]
    async fn postgres_outgoing_authorization_requires_exact_live_proof()
    -> Result<(), Box<dyn std::error::Error>> {
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let mut admin = PgConnection::connect(&url).await?;
        let schema = format!("coin_op_auth_{}", Uuid::now_v7().simple());
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&mut admin)
            .await?;
        let options: PgConnectOptions = url.parse()?;
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect_with(options.options([("search_path", schema.as_str())]))
            .await?;
        oteryn_db::migrate(&pool).await?;
        let operation = Uuid::now_v7();
        let sender = Uuid::now_v7();
        let recipient = Uuid::now_v7();
        let session = [1_u8; 32];
        let allowed: bool = sqlx::query_scalar(
            "SELECT wallet_consume_op_authorization($1,'browser_transfer',$2,$3,5,'',$4,false)",
        )
        .bind(operation)
        .bind(sender)
        .bind(recipient)
        .bind(session.as_slice())
        .fetch_one(&pool)
        .await?;
        assert!(!allowed);
        sqlx::query(
            "INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES
              ($1,'sender@example.test','fixture','active','en',now()),
              ($2,'recipient@example.test','fixture','active','en',now())",
        )
        .bind(sender)
        .bind(recipient)
        .execute(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at)
             VALUES($1,$2,repeat('c',64),'fixture',now()+interval '1 hour',now()+interval '1 day')",
        ).bind(session.as_slice()).bind(sender).execute(&pool).await?;
        let funding = Uuid::now_v7();
        let mut tx = pool.begin().await?;
        ledger::lock(&mut tx, sender).await?;
        sqlx::query("INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES ($1,'adjustment',$2,50)")
            .bind(funding).bind(sender).execute(&mut *tx).await?;
        ledger::entry(&mut tx, funding, sender, 50, 0).await?;
        tx.commit().await?;

        let transfer = Binding {
            operation,
            sender,
            recipient,
            amount: 5,
            effect: Effect::BrowserTransfer,
            context: "",
        };
        let ledger = Ledger::new(
            pool.clone(),
            WalletFlags { enabled: true },
            DatabasePolicy,
            DatabasePolicy,
            DatabasePolicy,
        )
        .with_coin_maturity(true);
        assert!(
            ledger
                .authorized_browser_transfer(&transfer, &session)
                .await
                .is_err()
        );
        let mut tx = pool.begin().await?;
        assert_eq!(
            prepare_in(&mut tx, &transfer, &session).await?,
            Challenge::Email
        );
        tx.commit().await?;
        assert!(
            ledger
                .authorized_browser_transfer(&transfer, &session)
                .await
                .is_err()
        );
        let code = email_code(&pool, &transfer).await?;
        let mut tx = pool.begin().await?;
        assert_eq!(
            prepare_in(&mut tx, &transfer, &session).await?,
            Challenge::Email
        );
        assert!(!approve_in(&mut tx, &transfer, &session, Some(Uuid::now_v7()), false).await?);
        assert!(approve_in(&mut tx, &transfer, &session, Some(code), false).await?);
        assert!(!approve_in(&mut tx, &transfer, &session, Some(code), false).await?);
        tx.commit().await?;

        let changed = Binding {
            amount: 6,
            ..transfer
        };
        assert!(matches!(
            ledger.authorized_browser_transfer(&changed, &session).await,
            Err(Error::Refused(Refusal::IdempotencyConflict))
        ));
        assert!(
            ledger
                .authorized_browser_transfer(&transfer, &[2_u8; 32])
                .await
                .is_err()
        );
        assert!(matches!(
            ledger
                .authorized_browser_transfer(&transfer, &[1_u8; 31])
                .await,
            Err(Error::Refused(Refusal::InvalidIdentifier))
        ));
        assert!(matches!(
            ledger
                .browser_transfer(operation, sender, recipient, transfer.amount)
                .await,
            Err(Error::Refused(Refusal::TransferStateUnknown))
        ));
        let held_at: time::OffsetDateTime = sqlx::query_scalar(
            "INSERT INTO audit_log (actor,action,target,before,after,request_id)
             VALUES ($1,'identity.password_reset_completed','password-reset','null','null',uuidv7())
             RETURNING created_at",
        )
        .bind(sender)
        .fetch_one(&pool)
        .await?;
        let held = ledger
            .authorized_browser_transfer(&transfer, &session)
            .await;
        assert!(
            matches!(
                held,
                Err(Error::Refused(Refusal::SensitiveHold { until }))
                    if until == held_at + time::Duration::hours(24)
            ),
            "{held:?}"
        );
        let mut tx = pool.begin().await?;
        let reviewed = crate::recovery_events_in(&mut tx, sender).await?;
        crate::lift_recovery_hold_in(
            &mut tx,
            Uuid::now_v7(),
            sender,
            recipient,
            "Reviewed",
            &reviewed,
        )
        .await?;
        crate::freeze_outgoing_in(
            &mut tx,
            Uuid::now_v7(),
            sender,
            recipient,
            "review",
            "Reviewed",
        )
        .await?;
        tx.commit().await?;
        assert!(matches!(
            ledger
                .authorized_browser_transfer(&transfer, &session)
                .await,
            Err(Error::Refused(Refusal::OutgoingFrozen))
        ));
        assert_eq!(ledger.balance(sender).await?.available, 50);
        assert_eq!(ledger.balance(recipient).await?.available, 0);
        let mut tx = pool.begin().await?;
        crate::unfreeze_outgoing_in(&mut tx, Uuid::now_v7(), sender, recipient, "Reviewed").await?;
        tx.commit().await?;
        let first = ledger
            .authorized_browser_transfer(&transfer, &session)
            .await?;
        let mut tx = pool.begin().await?;
        crate::freeze_outgoing_in(
            &mut tx,
            Uuid::now_v7(),
            sender,
            recipient,
            "review",
            "Reviewed",
        )
        .await?;
        tx.commit().await?;
        let replay = ledger
            .authorized_browser_transfer(&transfer, &session)
            .await?;
        assert!(matches!(
            ledger
                .authorized_browser_transfer(&transfer, &[2_u8; 32])
                .await,
            Err(Error::Refused(Refusal::AccountDenied))
        ));
        assert!(replay.replayed);
        assert_eq!(first.available_after, replay.available_after);
        assert_eq!(first.occurred_at, replay.occurred_at);
        assert_eq!(ledger.balance(recipient).await?.available, 5);
        assert!(!legacy_transfer_replay(&pool, operation).await?);
        let notices: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM outbox WHERE kind='notify.email' AND idempotency_key=$1",
        )
        .bind(format!("wallet-transfer:{operation}"))
        .fetch_one(&pool)
        .await?;
        assert_eq!(notices, 1);

        let mut tx = pool.begin().await?;
        crate::unfreeze_outgoing_in(&mut tx, Uuid::now_v7(), sender, recipient, "Reviewed").await?;
        tx.commit().await?;

        let known = Binding {
            operation: Uuid::now_v7(),
            ..transfer
        };
        let mut tx = pool.begin().await?;
        assert_eq!(
            prepare_in(&mut tx, &known, &session).await?,
            Challenge::Ready
        );
        tx.commit().await?;
        assert!(
            !ledger
                .authorized_browser_transfer(&known, &session)
                .await?
                .replayed
        );

        let legacy = Binding {
            operation: Uuid::now_v7(),
            ..transfer
        };
        ledger
            .clone()
            .with_coin_wire_v2_required(false)
            .transfer(legacy.operation, sender, recipient, legacy.amount)
            .await?;
        let mut tx = pool.begin().await?;
        assert_eq!(
            prepare_in(&mut tx, &legacy, &session).await?,
            Challenge::Ready
        );
        tx.commit().await?;
        assert!(
            legacy_transfer_replay(&pool, legacy.operation).await?,
            "an unused proof must not hide an existing legacy receipt"
        );

        for effect in [Effect::BazaarBid, Effect::BazaarPayment] {
            let binding = Binding {
                effect,
                operation: Uuid::now_v7(),
                amount: 101,
                context: "auction",
                ..transfer
            };
            let mut tx = pool.begin().await?;
            ledger::lock(&mut tx, sender).await?;
            assert!(consume_in(&mut tx, &binding, &session).await.is_err());
            assert_eq!(
                prepare_in(&mut tx, &binding, &session).await?,
                Challenge::Email
            );
            tx.commit().await?;
            let code = email_code(&pool, &binding).await?;
            let mut tx = pool.begin().await?;
            assert_eq!(
                prepare_in(&mut tx, &binding, &session).await?,
                Challenge::Email
            );
            assert!(approve_in(&mut tx, &binding, &session, Some(code), false).await?);
            let changed = Binding {
                context: "another auction",
                ..binding
            };
            assert!(consume_in(&mut tx, &changed, &session).await.is_err());
            consume_in(&mut tx, &binding, &session).await?;
            tx.rollback().await?;
            let mut tx = pool.begin().await?;
            assert_eq!(
                prepare_in(&mut tx, &binding, &session).await?,
                Challenge::Email
            );
            assert!(approve_in(&mut tx, &binding, &session, Some(code), false).await?);
            consume_in(&mut tx, &binding, &session).await?;
            assert!(consume_in(&mut tx, &binding, &session).await.is_err());
            tx.commit().await?;
        }

        let quote_digest = "a".repeat(64);
        let grant = Binding {
            effect: Effect::StoreGrant,
            operation: Uuid::now_v7(),
            recipient: sender,
            context: &quote_digest,
            ..transfer
        };
        let mut tx = pool.begin().await?;
        bind_store_grant_in(&mut tx, &quote_digest, &session).await?;
        assert!(
            consume_store_grant_in(&mut tx, grant.operation, sender, grant.amount)
                .await
                .is_err()
        );
        assert_eq!(
            prepare_in(&mut tx, &grant, &session).await?,
            Challenge::Ready
        );
        sqlx::query(
            "INSERT INTO audit_log (actor,action,target,before,after,request_id)
             VALUES ($1,'identity.password_reset_completed','password-reset','null','null',uuidv7())",
        )
        .bind(sender)
        .execute(&mut *tx)
        .await?;
        assert!(matches!(
            consume_store_grant_in(&mut tx, grant.operation, sender, grant.amount).await,
            Err(Error::Refused(Refusal::SensitiveHold { .. }))
        ));
        tx.rollback().await?;

        let mut tx = pool.begin().await?;
        bind_store_grant_in(&mut tx, &quote_digest, &session).await?;
        assert_eq!(
            prepare_in(&mut tx, &grant, &session).await?,
            Challenge::Ready
        );
        consume_store_grant_in(&mut tx, grant.operation, sender, grant.amount).await?;
        assert!(
            tx.commit().await.is_err(),
            "grant consumption requires the exact stored order"
        );

        let mut tx = pool.begin().await?;
        bind_store_grant_in(&mut tx, &quote_digest, &session).await?;
        assert_eq!(
            prepare_in(&mut tx, &grant, &session).await?,
            Challenge::Ready
        );
        consume_store_grant_in(&mut tx, grant.operation, sender, grant.amount).await?;
        sqlx::query(
            "INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'store_purchase',$2,-$3)",
        ).bind(grant.operation).bind(sender).bind(grant.amount).execute(&mut *tx).await?;
        sqlx::query(
            "INSERT INTO store_purchase_requests(purchase_request_id,account_id,request_bytes,request_digest,result,answer_bytes)
             VALUES($1,$2,'{}',$3,'ACCEPTED','{}')",
        ).bind(grant.operation).bind(sender).bind(&quote_digest).execute(&mut *tx).await?;
        sqlx::query(
            "INSERT INTO store_orders(order_id,purchase_request_id,account_id,character_id,world_id,wallet_operation_id,wallet_idempotency_key,currency,total_price)
             VALUES(uuidv7(),$1,$2,uuidv7(),uuidv7(),$1,$1::text,'COINS',$3)",
        ).bind(grant.operation).bind(sender).bind(grant.amount).execute(&mut *tx).await?;
        tx.commit().await?;
        approved_browser_in(&pool, &grant, &session).await?;
        let different_grant = Binding {
            context: "different quote",
            ..grant
        };
        assert!(matches!(
            approved_browser_in(&pool, &different_grant, &session).await,
            Err(Error::Refused(Refusal::IdempotencyConflict))
        ));
        pool.close().await;
        sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&mut admin)
            .await?;
        Ok(())
    }
}
