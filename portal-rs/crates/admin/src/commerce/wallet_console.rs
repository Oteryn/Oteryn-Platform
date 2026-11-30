use super::http::{Locale, failure};
use super::*;
use askama::Template;
use axum::{
    Extension,
    extract::{Query, State, rejection::QueryRejection},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use oteryn_wallet::admin_view::{Lot, Snapshot};
use oteryn_web::session::BrowserSession;
use std::sync::Arc;
use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};

#[derive(Deserialize)]
pub(super) struct Filter {
    account: Uuid,
    after: Option<Uuid>,
}

struct Action {
    key: &'static str,
    request: Uuid,
}

struct AuditAction {
    label: String,
    actor: Option<Uuid>,
    target: String,
    reason: Option<String>,
    request: Uuid,
    at: String,
}

#[derive(Template)]
#[template(path = "admin/wallet_console.html", config = "src/web_askama.toml")]
struct Page {
    locale: Locale,
    account: Uuid,
    after: Option<Uuid>,
    wallet: Snapshot,
    recovery_deadline: Option<String>,
    recovery_review: Uuid,
    audit: Vec<AuditAction>,
    actions: Vec<Action>,
    csrf: String,
}

impl Page {
    fn lot_days(&self) -> impl Iterator<Item = &[Lot]> {
        self.wallet
            .lots
            .chunk_by(|left, right| Self::date(left) == Self::date(right))
    }

    fn date(lot: &Lot) -> time::Date {
        lot.matures_at.to_offset(UtcOffset::UTC).date()
    }
}

pub(super) async fn page<A: rbac::AccountStateReader, E: Effects>(
    State(service): State<Arc<Commerce<A, E>>>,
    Extension(context): Extension<rbac::CheckContext>,
    Extension(session): Extension<BrowserSession>,
    headers: HeaderMap,
    filter: Result<Query<Filter>, QueryRejection>,
) -> Response {
    let locale = Locale::from_headers(&headers);
    let permission = Command::UnfreezeOutgoing;
    if let Err(error) = permission.validate(service.flags) {
        return failure(locale, error);
    }
    if let Err(error) = service.authorize(context, &permission).await {
        return failure(locale, error);
    }
    let Ok(Query(Filter { account, after })) = filter else {
        return failure(locale, Error::Invalid);
    };
    if !valid_id(account) || after.is_some_and(|id| !valid_id(id)) {
        return failure(locale, Error::Invalid);
    }
    match load(&service.pool, locale, context.account, account, after).await {
        Ok(Some(mut page)) => {
            if context.account != account {
                let Ok(csrf) = session.csrf_token().await else {
                    return failure(locale, Error::Unavailable);
                };
                page.csrf = csrf;
                page.actions = [
                    "freeze-outgoing",
                    "unfreeze-outgoing",
                    "lift-recovery-hold",
                    "reverse-transfer",
                ]
                .map(|key| Action {
                    key,
                    request: if key == "lift-recovery-hold" {
                        page.recovery_review
                    } else {
                        Uuid::now_v7()
                    },
                })
                .into();
            }
            oteryn_web::render(&page)
        }
        Ok(None) => (StatusCode::NOT_FOUND, locale.text("account-not-found")).into_response(),
        Err(error) => failure(locale, error),
    }
}

async fn load(
    pool: &PgPool,
    locale: Locale,
    actor: Uuid,
    account: Uuid,
    after: Option<Uuid>,
) -> Result<Option<Page>, Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL statement_timeout = '3s'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *tx)
        .await?;
    let Some(wallet) = oteryn_wallet::admin_view::read_in(&mut tx, account, after)
        .await
        .map_err(wallet_action_error)?
    else {
        return Ok(None);
    };
    let rows = sqlx::query(
        "SELECT action, actor, target, request_id, created_at,
                COALESCE(after->>'reason', after->>'freeze_note') AS reason
         FROM audit_log
         WHERE created_at >= transaction_timestamp() - interval '90 days'
           AND ((target=$1 AND action IN (
                    'wallet.outgoing_frozen', 'wallet.outgoing_unfrozen',
                    'wallet.recovery_hold_lifted', 'wallet.outgoing_lifted',
                    'commerce.wallet.adjusted'))
                OR (action='wallet.transfer_reversed'
                    AND (after->>'sender'=$1 OR after->>'recipient'=$1)))
         ORDER BY created_at DESC, id DESC LIMIT 25",
    )
    .bind(account.to_string())
    .fetch_all(&mut *tx)
    .await?;
    // The request ID already carried by the form binds the snapshot to this
    // actor, target and the same database view used to render the deadline.
    let recovery_review = Uuid::now_v7();
    if actor != account {
        let events = oteryn_wallet::recovery_events_in(&mut tx, account)
            .await
            .map_err(wallet_action_error)?;
        sqlx::query(
            "INSERT INTO audit_log(actor,action,target,before,after,request_id)
             VALUES($1,'wallet.recovery_hold_reviewed',$2,'null',$3,$4)",
        )
        .bind(actor)
        .bind(account.to_string())
        .bind(json!({"event_keys":events}))
        .bind(recovery_review)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;

    let audit = rows
        .into_iter()
        .map(|row| {
            let key = match row.try_get::<&str, _>("action")? {
                "wallet.outgoing_frozen" => "wallet-audit-frozen",
                "wallet.outgoing_unfrozen" => "wallet-audit-unfrozen",
                "wallet.recovery_hold_lifted" => "wallet-audit-hold-lifted",
                "wallet.outgoing_lifted" => "wallet-audit-legacy-lift",
                "wallet.transfer_reversed" => "wallet-audit-reversed",
                "commerce.wallet.adjusted" => "wallet-audit-adjusted",
                _ => return Err(Error::Unavailable),
            };
            Ok(AuditAction {
                label: locale.text(key),
                actor: row.try_get("actor")?,
                target: row.try_get("target")?,
                reason: row.try_get("reason")?,
                request: row.try_get("request_id")?,
                at: timestamp(row.try_get("created_at")?)?,
            })
        })
        .collect::<Result<Vec<_>, Error>>()?;
    let recovery_deadline = wallet.recovery_hold_until.map(timestamp).transpose()?;
    Ok(Some(Page {
        locale,
        account,
        after,
        wallet,
        recovery_deadline,
        recovery_review,
        audit,
        actions: Vec::new(),
        csrf: String::new(),
    }))
}

fn timestamp(value: OffsetDateTime) -> Result<String, Error> {
    value
        .to_offset(UtcOffset::UTC)
        .format(&Rfc3339)
        .map_err(|_| Error::Unavailable)
}

pub(super) async fn check_target<A: rbac::AccountStateReader, E: Effects>(
    service: &Commerce<A, E>,
    context: rbac::CheckContext,
    command: &Command,
    account: Uuid,
    target: Uuid,
) -> Result<(), Error> {
    if !valid_id(account) {
        return Err(Error::Invalid);
    }
    match command {
        Command::FreezeOutgoing { .. } | Command::UnfreezeOutgoing | Command::LiftRecoveryHold
            if target == account =>
        {
            Ok(())
        }
        Command::ReverseTransfer => {
            command.validate(service.flags)?;
            service.authorize(context, command).await?;
            let (sender, recipient, _) =
                oteryn_wallet::transfer_parties_in(&mut *service.pool.acquire().await?, target)
                    .await
                    .map_err(wallet_action_error)?;
            // Transfer parties are immutable. The mutation rechecks both under
            // its transaction's locks, including self-targeting and live MFA.
            if sender == account || recipient == account {
                Ok(())
            } else {
                Err(Error::Invalid)
            }
        }
        _ => Err(Error::Invalid),
    }
}
